# Tauri2 脚手架快速搭建方案

> **本文定位**：一份自包含的技术说明书。任何 AI 或开发者读完本文，即可搭建一套可运行的 Tauri 2 桌面应用半成品——技术栈、目录骨架、分层约定、工程红线全部固化。
>
> **前置假设**：项目已通过 `pnpm create tauri-app` 完成初始化（交互向导由人工执行，见 §7 Phase 0）。本文档负责的是**在此基础上快速对齐到目标架构**。
>
> **本文不含任何业务领域设计**，只解决「用什么技术、目录长什么样、代码放哪里、怎么验证」四个问题。

---

## 1. 架构总览

```
┌──────────────── 桌面应用（Tauri 2）────────────────┐
│  系统 WebView（Windows WebView2 / macOS WKWebView） │
│  ┌──────────── React 19 前端 ────────────┐          │
│  │ pages/      页面（业务自建）          │          │
│  │ components/ UI 封装 + 业务组件         │          │
│  │ core/       路由 / 数据 / IPC / 配置  │          │
│  │ store/      全局状态                  │          │
│  │ types/      类型定义                  │          │
│  └──────────────┬───────────────────────┘          │
└─────────────────┼──────────────────────────────────┘
      invoke ↓            ↑ event        ↓ invoke
┌──────────────── Rust 后端 ────────────────────────┐
│  lib.rs        命令注册入口 + 启动钩子              │
│  <modules>/    业务模块（自建）                     │
│  logging.rs    日志初始化                           │
│  fs_helper.rs  文件读写                             │
│  net.rs        网络请求                             │
│  db.rs         数据访问（引擎侧）                    │
└───────────────┬───────────────────────────────────┘
                ↓
        SQLite（本地单文件数据库）
```

**分层铁律**

| 层 | 职责 | 禁止 |
|---|---|---|
| 页面 `pages/` | 业务编排与展示 | 禁止直接写 SQL、禁止裸 `invoke` |
| 数据 `core/mapper/` | 全部 SQL 与数据读写 | 禁止写 UI 逻辑 |
| 后端 `src-tauri/src/` | 计算、原生能力、长期任务 | 禁止做前端页面逻辑 |
| 通信 | 仅经 Tauri command（请求-响应）/ event（单向推送） | 禁止绕过 IPC 直连 |

---

## 2. 技术栈

### 2.1 前端

| 维度 | 选型 | 版本 | 约束 |
|---|---|---|---|
| 框架 | React | 19.x | 函数组件 + Hooks |
| 语言 | TypeScript | 5.x+ | `strict` + `noUnusedLocals` + `noUnusedParameters`；`typecheck` 必须 0 错 0 警 |
| 构建 | Vite | 7.x | 端口固定 `1420` + `strictPort` |
| 桌面壳 | Tauri | 2.x | 路由**必须** `HashRouter`（`tauri://` 协议无 SPA fallback） |
| UI 库 | antd | v5 | **必须**经 `components/ui` 封装，业务代码禁裸用 antd |
| 图标 | lucide-react | — | 统一图标库，禁混用多套 |
| 路由 | react-router-dom | v7 | `createHashRouter`，路径常量集中在 `paths.ts` |
| 状态 | Redux Toolkit + react-redux | 2.x | Redux **仅放跨页面全局状态**（如主题）；页面局部状态用 `useState` |
| 样式 | SCSS，与 tsx 严格分离 | — | 颜色/尺寸只用 CSS 变量令牌；禁内联魔法数；用 `@use` 不用 `@import` |
| 测试 | vitest | — | 与 vite 配置共用 |
| 包管理 | pnpm | — | |

### 2.2 后端（Rust）

| 维度 | 选型 | 版本 | features |
|---|---|---|---|
| 框架 | tauri | 2.x | — |
| 序列化 | serde / serde_json | 1.x | `derive` |
| 异步 | tokio | 1.x | `sync` `rt` `time` `process` |
| HTTP | reqwest | 0.12 | `json` `stream` |
| 数据库 | tauri-plugin-sql | 2.x | `sqlite` |
| 日志 | tracing / tracing-subscriber / tracing-appender | 0.1 / 0.3 / 0.2 | `env-filter` |
| 时间 | chrono | 0.4 | — |
| 工具 | regex | 1.x | 线性时间实现 |

### 2.3 Tauri 插件（按需开启）

```json5
// package.json
"dependencies": {
  "@tauri-apps/api": "^2",
  "@tauri-apps/plugin-sql": "^2",        // SQLite
  "@tauri-apps/plugin-fs": "^2",          // 文件读写
  "@tauri-apps/plugin-dialog": "^2",      // 系统对话框
  "@tauri-apps/plugin-opener": "^2",      // 打开外部链接/路径
  "@tauri-apps/plugin-http": "^2",        // 前端直发 HTTP
  "@tauri-apps/plugin-notification": "^2",// 系统通知
  "@tauri-apps/plugin-store": "^2"        // 键值存储
}
```

每个插件都需在 `src-tauri/capabilities/default.json` 里声明权限，**最小权限原则**。

---

## 3. 目录骨架

照此结构创建空目录即可：

```text
<project>/
├─ src/                                # 前端
│  ├─ main.tsx                         # 入口：挂 ThemeProvider + RouterProvider
│  ├─ App.tsx                          # 应用壳（不含业务）
│  ├─ styles/
│  │  ├─ tokens.scss                   # 设计令牌（CSS 变量：颜色/圆角/间距/字号）
│  │  └─ global.scss                   # 全局重置 + 基础排版
│  ├─ pages/                           # 页面（按业务模块分目录）
│  │  └─ home/
│  │     ├─ index.tsx                  # 页面主文件
│  │     ├─ index.scss                 # 页面样式（与 tsx 分离）
│  │     └─ components/                # 页面私有组件（不放公共目录）
│  ├─ components/
│  │  ├─ ui/                           # UI 封装层（antd 之上）
│  │  │  ├─ index.ts                   # 统一导出入口
│  │  │  ├─ Button.tsx / Card.tsx / Modal.tsx / Input.tsx / Select.tsx
│  │  │  ├─ notify.tsx                 # useNotify() 全局消息 hook
│  │  │  └─ *.scss                     # 配套样式
│  │  └─ icons/                        # 内联 SVG 图标
│  ├─ core/
│  │  ├─ router/
│  │  │  ├─ index.tsx                  # createHashRouter + 路由表
│  │  │  └─ paths.ts                   # 路径常量（唯一来源）
│  │  ├─ ipc/                          # Tauri command 封装
│  │  │  └─ index.ts                   # invoke 统一入口 + 命令名常量
│  │  ├─ mapper/                       # 数据访问层（SQL 全部在此层）
│  │  │  └─ *.ts                       # 一模块一文件
│  │  ├─ file/                         # 本地文件持久化（可选）
│  │  ├─ config/                       # 全局常量（APP_NAME / isTauri / API_BASE）
│  │  ├─ db/                           # 数据库服务（建表执行 + 连接管理）
│  │  └─ store/
│  │     ├─ persistence.ts             # KV 读写封装
│  │     └─ themeSlice.ts              # 主题状态
│  ├─ types/
│  │  ├─ core.d.ts                     # 全局类型与枚举
│  │  ├─ database.d.ts                 # 数据库行类型（与建表语句同步）
│  │  └─ shims.d.ts                    # 动态 import 库的类型补充
│  ├─ hooks/                           # 自定义 hooks
│  └─ utils/
│     ├─ format.ts                     # 格式化函数
│     └─ logger.ts                     # 日志封装（替代裸 console）
│
├─ src-tauri/                          # 后端
│  ├─ Cargo.toml
│  ├─ tauri.conf.json                  # 应用配置（窗口、构建、权限）
│  ├─ capabilities/
│  │  └─ default.json                  # 权限声明
│  └─ src/
│     ├─ main.rs                       # 入口
│     ├─ lib.rs                        # 命令注册 + 启动钩子
│     ├─ logging.rs                    # tracing 初始化（控制台 + 滚动文件）
│     ├─ fs_helper.rs                  # 文件读写助手
│     ├─ net.rs                        # HTTP 请求封装
│     └─ db.rs                         # 数据库连接（后端侧）
│
├─ .workbuddy/                         # AI 工作记忆（内容见附录 B）
│  └─ memory/
│     ├─ MEMORY.md                     #   项目长期约定（单一来源）
│     └─ YYYY-MM-DD.md                 #   每日工作日志（追加式）
├─ .workspace/                         # 工程元数据
│  └─ .norms/                          # 开发规范（事实源，完整内容见附录 A）
│     ├─ README.md                     #   通用总则
│     ├─ frontend.md                   #   前端规范
│     ├─ backend.md                    #   后端规范
│     └─ git-commit.md                 #   提交协作规范
├─ docs/                               # 设计文档
├─ package.json
├─ tsconfig.json
├─ vite.config.ts
├─ eslint.config.js
└─ .gitignore
```

---

## 4. 关键配置模板

### 4.1 `tsconfig.json` 要点

```jsonc
{
  "compilerOptions": {
    "target": "ES2022",
    "lib": ["ES2022", "DOM", "DOM.Iterable"],
    "module": "ESNext",
    "moduleResolution": "bundler",
    "jsx": "react-jsx",
    "strict": true,
    "noUnusedLocals": true,        // 强制
    "noUnusedParameters": true,    // 强制
    "noFallthroughCasesInSwitch": true,
    "skipLibCheck": true,
    "baseUrl": ".",
    "paths": { "@/*": ["src/*"] }
  },
  "include": ["src"]
}
```

### 4.2 `vite.config.ts` 要点

```ts
import { defineConfig } from 'vite'
import react from '@vitejs/plugin-react'
import path from 'node:path'

export default defineConfig({
  plugins: [react()],
  resolve: { alias: { '@': path.resolve(__dirname, 'src') } },
  server: {
    port: 1420,       // 固定端口，与 tauri.conf.json 的 devUrl 对齐
    strictPort: true  // 端口被占用直接报错，不静默漂移
  }
})
```

### 4.3 `package.json` scripts

```json
{
  "scripts": {
    "dev": "vite",
    "build": "tsc && vite build",
    "preview": "vite preview",
    "typecheck": "tsc --noEmit",
    "tauri": "tauri dev",
    "tauri:build": "tauri build"
  }
}
```

### 4.4 `tauri.conf.json` 要点

```jsonc
{
  "$schema": "https://schema.tauri.app/config/2",
  "productName": "your-app",
  "identifier": "com.yourcompany.yourapp",
  "build": {
    "beforeDevCommand": "pnpm dev",
    "devUrl": "http://localhost:1420",
    "beforeBuildCommand": "pnpm build",
    "frontendDist": "../dist"
  },
  "app": {
    "windows": [{
      "title": "Your App",
      "width": 1280,
      "height": 800,
      "minWidth": 960,
      "minHeight": 600
    }],
    "security": { "csp": null }
  },
  "bundle": { "active": true, "targets": "all" }
}
```

---

## 5. 基础代码模板

### 5.1 前端入口 `main.tsx`

```tsx
import React from 'react'
import ReactDOM from 'react-dom/client'
import { RouterProvider } from 'react-router-dom'
import { App as AntdApp, ConfigProvider, theme } from 'antd'
import zhCN from 'antd/locale/zh_CN'
import { router } from './core/router'
import './styles/tokens.scss'
import './styles/global.scss'

const isDark = window.matchMedia('(prefers-color-scheme: dark)').matches

ReactDOM.createRoot(document.getElementById('root')!).render(
  <React.StrictMode>
    <ConfigProvider
      locale={zhCN}
      theme={{ algorithm: isDark ? theme.darkAlgorithm : theme.defaultAlgorithm }}
    >
      <AntdApp>
        <RouterProvider router={router} />
      </AntdApp>
    </ConfigProvider>
  </React.StrictMode>
)
```

### 5.2 路由 `core/router/index.tsx`

```tsx
import { createHashRouter } from 'react-router-dom'
import HomePage from '@/pages/home'
import { PATHS } from './paths'

export const router = createHashRouter([
  { path: '/', element: <HomePage /> },
])
```

> ⚠️ 必须用 `createHashRouter`（而非 `createBrowserRouter`）——Tauri 走 `tauri://` 协议，没有 SPA fallback。

### 5.3 IPC 封装 `core/ipc/index.ts`

```ts
import { invoke } from '@tauri-apps/api/core'

/** 所有后端命令在此登记，避免散落字符串 */
export const COMMANDS = {
  // ping: 'ping',
} as const

export function invokeCommand<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  return invoke<T>(cmd, args)
}

/** 订阅后端事件，返回取消订阅函数 */
export async function listenEvent<T>(
  event: string,
  handler: (payload: T) => void
): Promise<() => void> {
  const unlisten = await import('@tauri-apps/api/event').then((m) =>
    m.listen<T>(event, (e) => handler(e.payload))
  )
  return unlisten
}
```

**业务代码只从这里调用后端，禁止裸 `invoke`：**

```ts
// ✅ 正确
import { invokeCommand } from '@/core/ipc'
const data = await invokeCommand<MyType>('get_items', { id: 1 })

// ❌ 禁止：业务代码裸调 invoke
import { invoke } from '@tauri-apps/api/core'
```

> **类型契约铁律**：所有与 Rust 交互的接口类型，**必须与 Rust 侧 `struct` 字段严格对齐**（名称、类型、可选性一一对应），并统一维护在 `types/core.d.ts` / `types/database.d.ts`。
>
> 原因：Tauri 的前后端类型转换发生在运行时，TypeScript **无法在编译期发现**字段名拼写不一致——只能在运行时拿到 `undefined`。把契约集中到类型文件，改 Rust 时同步改类型，才能在 IDE 里立刻看到所有受影响调用点。
>
> ```ts
> // types/core.d.ts —— 与 Rust struct ItemInfo 字段严格对齐
> export interface ItemInfo {
>   id: string
>   name: string
>   createdAt: number   // Rust: i64 epoch 毫秒
>   extra: string | null // Rust: Option<String>
> }
> ```

### 5.4 全局消息 `components/ui/notify.tsx`

```tsx
import { App } from 'antd'

/** 全局消息 hook——必须走此封装，禁静态 import { message } from 'antd' */
export function useNotify() {
  const { message, notification, modal } = App.useApp()
  return { message, notification, modal }
}
```

> 静态 `message` 会脱离 `<App>` 上下文，导致主题不跟随、位置被遮挡。

### 5.5 数据层 mapper 范式

```ts
// core/mapper/item-mapper.ts
import { invokeCommand } from '@/core/ipc'

// SQL 全部封装在此层，页面不接触 SQL 细节
export async function listItems(): Promise<Item[]> {
  return invokeCommand<Item[]>('list_items')
}
```

### 5.6 后端命令与插件注册 `lib.rs`

> ⚠️ **Tauri 2 的每个插件必须在 `Builder` 链上显式注册**，漏注册会导致前端调用对应 API 时直接报错（如「sql not allowed」「plugin not found」）。

```rust
mod logging;
mod fs_helper;
mod net;

use serde::Serialize;

// ---------- 探活命令 ----------
#[derive(Serialize)]
struct PingResult { pong: bool }

#[tauri::command]
fn ping() -> PingResult {
    PingResult { pong: true }
}

// ---------- 主入口 ----------
pub fn run() {
    logging::init();
    tauri::Builder::default()
        // ⚠️ 插件必须在此注册——用了哪些就注册哪些，顺序不敏感
        .plugin(tauri_plugin_fs::init())                          // 文件读写
        .plugin(tauri_plugin_dialog::init())                      // 系统对话框
        .plugin(tauri_plugin_opener::init())                      // 打开链接/路径
        .plugin(tauri_plugin_notification::init())                // 系统通知
        // ⚠️ 以下两个插件初始化方式与普通插件不同（Builder 模式）
        .plugin(tauri_plugin_sql::Builder::default().build())     // 数据库
        .plugin(tauri_plugin_store::Builder::new().build())       // 键值存储
        .invoke_handler(tauri::generate_handler![ping])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
```

**插件注册速查**

| 插件 | 注册写法 |
|---|---|
| `fs` / `dialog` / `opener` / `notification` / `shell` / `http` / `log` | `tauri_plugin_xxx::init()` |
| `sql` | `tauri_plugin_sql::Builder::default().build()` |
| `store` | `tauri_plugin_store::Builder::new().build()` |

> 注册 ≠ 授权。前端能否调用还取决于 `src-tauri/capabilities/default.json` 的权限声明，**两者都要配**。

### 5.7 日志 `logging.rs`

```rust
use tracing_subscriber::{fmt, EnvFilter};

pub fn init() {
    let filter = EnvFilter::try_from_env("APP_LOG")
        .unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .init();
}
```

### 5.8 设计令牌 `styles/tokens.scss`

```scss
:root {
  --color-bg: #ffffff;
  --color-bg-subtle: #fafafa;
  --color-border: #e4e4e7;
  --color-text: #18181b;
  --color-text-muted: #71717a;
  --color-primary: #0284c7;
  --color-danger: #ef4444;
  --color-success: #16a34a;
  --radius-sm: 6px;
  --radius-md: 10px;
  --radius-lg: 14px;
  --space-1: 4px;
  --space-2: 8px;
  --space-3: 12px;
  --space-4: 16px;
}

:root.dark {
  --color-bg: #18181b;
  --color-bg-subtle: #27272a;
  --color-border: #3f3f46;
  --color-text: #fafafa;
  --color-text-muted: #a1a1aa;
  /* 其余令牌同理覆盖 */
}
```

> 组件样式一律引用变量：`color: var(--color-text);`，禁止硬编码色值。

---

## 6. 工程红线

### 6.1 验证门禁

```bash
npm run typecheck   # tsc --noEmit，必须 0 error 0 warning
cd src-tauri && cargo check   # 必须通过
```

- 🚫 **调试阶段禁止手动跑 `npm run build`**——会产出 `dist*` 目录污染 Tauri 的 `frontendDist` 解析
- 🚫 **禁止提交时带 typecheck error**——编译器是唯一裁判
- 禁止在代码里留 `console.log`，统一走 `utils/logger.ts`

### 6.2 依赖管理

- 新增依赖只登记进 `package.json` / `Cargo.toml`
- AI/脚本 **不执行** `pnpm install` / `npm install`——由人确认后执行
- 避免引入多个同类库（如同时用 3 个 UI 库、3 个图标库）

### 6.3 代码组织

| 内容 | 必须放哪 |
|---|---|
| 页面业务组件 | `pages/<module>/components/`（不放公共目录） |
| 跨页面复用组件 | `components/<domain>/` |
| SQL / 数据访问 | `core/mapper/` |
| 后端调用 | `core/ipc/` |
| 类型定义 | `types/` |
| 常量 | `core/config/` |

### 6.4 注释规范

只写**为什么**（约束、陷阱、性能原因），不写**是什么**：

```ts
// ✅ 解释原因
// offsetWidth 不含边框，用 getBoundingClientRect 避免 1px 误差
const width = el.getBoundingClientRect().width

// ❌ 叙述代码
// 获取元素宽度
const width = el.offsetWidth
```

### 6.5 提交规范

- 一个语义一个提交，格式：`<type>(<scope>): <中文主题>`
- type：`feat` `fix` `refactor` `chore` `docs` `test`
- 提交前必须过验证门禁
- 不提交密钥、`.env`、`node_modules`、构建产物

---

## 7. 搭建执行清单

> **前置约定**：本文档从「项目已存在」开始。工程初始化（`pnpm create tauri-app`）由**人工完成**——它是交互式向导，涉及项目名、标识符、语言、包管理器、UI 模板等取舍，需要人来判断。

### Phase 0 · 项目初始化（人工，一次性）

由开发者执行：

```bash
pnpm create tauri-app
```

向导问答参考：

```text
? Project name (tauri-app) ›            # 项目名（同时作为目录名）
? Identifier (com.tauri-app.app) ›      # 应用唯一标识
? Choose which language to use for your frontend ›
    Rust (cargo)                        # ✅ 后端选 Rust
    TypeScript / JavaScript (pnpm…)      # ← 后续选择具体包管理器
    .NET (dotnet)                       # ❌ 不适用本文档
? Choose your package manager ›
    pnpm                                # ✅ 与本文档一致
? Choose your UI template ›
    React                               # ✅
? Choose your UI flavor ›
    TypeScript                          # ✅
```

**本文档适配的选择**：`Rust` + `pnpm` + `React` + `TypeScript`。

> 完成后请确认目录结构与 §3 大致一致；若 CLI 生成的版本与本文档有出入（如 Vite 端口、TS 配置项），以 **§4 的配置要求**为准覆盖。
>
> AI 协作说明：若确需自动化，`create-tauri-app` 支持非交互参数（已实测）：
>
> ```bash
> pnpm create tauri-app my-app \
>   --manager pnpm \
>   --template react-ts \
>   --identifier com.mycompany.myapp \
>   --tauri-version 2 \
>   --yes
> ```
>
> 但**不建议 AI 主动执行**——项目命名与标识符属于产品决策，且该命令会安装依赖、写入大量文件，应由人主导。

### Phase 1 · 基线对齐（30 分钟）

项目已就绪后，在此基础上补齐依赖与配置：

- [ ] 核对 `package.json` 的 scripts（§4.3），缺失则补
- [ ] 安装业务依赖：`pnpm add react react-dom react-router-dom antd @reduxjs/toolkit react-redux lucide-react @tauri-apps/api` + 所需插件
- [ ] 安装开发依赖：`pnpm add -D typescript vite @vitejs/plugin-react sass @types/react @types/react-dom vitest`
- [ ] 创建 §3 的完整目录结构（CLI 生成的骨架需要按本文档重组）
- [ ] 落地 `.workspace/.norms/` 四份规范文件（内容见**附录 A**，可直接复制）并加入版本库
- [ ] 初始化 `.workbuddy/memory/MEMORY.md`（内容见**附录 B**），填入本项目实际技术栈与命令
- [ ] 配置 `tsconfig.json`（§4.1）、`vite.config.ts`（§4.2，注意端口必须 1420 + `strictPort`）
- [ ] 按 §5.6 在 `lib.rs` 注册所有用到的插件（**漏注册必踩坑**）
- [ ] 配置 `capabilities/default.json` 权限声明
- [ ] Rust 侧添加依赖（§2.2），`cargo check` 通过
- [ ] 跑一次 `npm run tauri`，确认 CLI 原始工程能正常启动（基线可用再开始改造）

### Phase 2 · 前端基座（1 小时）

- [ ] 写 `styles/tokens.scss` + `global.scss`
- [ ] 写 `components/ui/`：`Button` `Card` `Modal` `Input` `Select` `Tag` + `notify.tsx` + `index.ts`
- [ ] 写 `core/router/`（`paths.ts` + `index.tsx`）
- [ ] 写 `core/ipc/index.ts`
- [ ] 写 `core/config/index.ts`（APP_NAME / isTauri）
- [ ] 写 `utils/logger.ts` + `utils/format.ts`
- [ ] 创建占位页 `pages/home/`，跑通路由跳转
- [ ] `npm run typecheck` EXIT 0

### Phase 3 · 后端基座（1 小时）

- [ ] 写 `logging.rs`（tracing 初始化）
- [ ] 写 `lib.rs`：**注册 `ping` 探活命令 + 显式注册所有插件**（§5.6）
- [ ] 写 `fs_helper.rs` + `net.rs`
- [ ] `capabilities/default.json` 配置插件权限（注册 ≠ 授权，两处都要配）
- [ ] `cargo check` 通过
- [ ] `npm run tauri` 启动，窗口正常显示，devtools 无报错

### Phase 4 · 数据层接入（1 小时，可选）

- [ ] 前端 `core/db/`：建表执行 + 连接管理
- [ ] 写第一个 mapper `core/mapper/example-mapper.ts`
- [ ] Rust 侧接口类型与 `types/core.d.ts` **逐字段核对一致**
- [ ] 验证读写链路正常
- [ ] 写 `types/database.d.ts`

### Phase 5 · 交付前检查

- [ ] `npm run typecheck` 0 error 0 warning
- [ ] `cargo check` 通过
- [ ] `npm run tauri` 启动无控制台报错
- [ ] 目录结构与 §3 一致
- [ ] **`lib.rs` 中所有用到的插件均已注册**（对照 §2.3 逐个核对）
- [ ] **`capabilities/default.json` 已声明对应权限**
- [ ] 前端接口类型与 Rust `struct` 字段逐一对齐（改 Rust 时同步改类型）
- [ ] 无 `console.log` 残留
- [ ] 无硬编码色值（全部走 `var(--color-*)`）
- [ ] `README.md` 写明启动方式

---

## 8. 常见坑位速查

| 坑 | 症状 | 解法 |
|---|---|---|
| 用了 `createBrowserRouter` | 刷新页面 404 | 改用 `createHashRouter` |
| 静态 `import { message } from 'antd'` | 提示不跟随主题 / 被遮挡 | 统一用 `useNotify()` |
| antd 组件裸用 | 样式不统一，难以定制 | 经 `components/ui` 封装 |
| vite 端口漂移 | Tauri 白屏连不上 | `strictPort: true` + 固定 1420 |
| 调试时跑了 `npm run build` | `dist` 被锁定，tauri 启动失败 | 删除 `dist` 目录，让 tauri 自动构建 |
| 组件直接调 `invoke` | 命令名散落难维护 | 统一走 `core/ipc` |
| CSS 硬编码颜色 | 深色模式下配色错乱 | 全部走 `var(--color-*)` 令牌 |
| `@import` 引入 scss | 控制台 deprecation 警告 | 改用 `@use` |
| 建表语句写在 mapper | 多次启动重复建表报错 | 建表统一在 `core/db/` 执行 |
| **插件未在 `lib.rs` 注册** | 前端调用插件 API 报 `plugin not found` | `Builder` 链上显式 `.plugin(...)`，§5.6 有完整写法 |
| **只注册插件未配权限** | 报 `xxx not allowed` | `capabilities/default.json` 也要声明，两者缺一不可 |
| **`sql` / `store` 用 `::init()`** | 编译不过 | 这两个是 Builder 模式（§5.6 速查表） |
| **Rust struct 改了前端类型没改** | 运行时拿到 `undefined`，TS 不报错 | 契约类型集中在 `types/core.d.ts`，改 Rust 必同步改 |
| `create-tauri-app` 走交互问答 | AI 自动化流程卡在向导 | 项目初始化交由人工执行（§7 Phase 0）；该命令虽支持 `--manager`/`--template`/`--yes`，但命名属产品决策 |
| 规范与代码冲突 | 后续改动各写各的，行为漂移 | **先改规范再改代码**，规范本身也走提交 |
| Rust 改了前端类型没同步 | 运行时 `undefined`，TS 不报错 | 契约类型集中在 `types/`，改 Rust 必同步改（§5.3） |
| 调试时跑了 `npm run build` | `dist` 被锁定，tauri 启动失败 | 删除 `dist`，让 tauri 自动构建 |

---

## 9. 后续演进方向

半成品搭建完成后，按需扩展：

| 方向 | 引入什么 |
|---|---|
| 数据同步 | 后端加 HTTP 服务端 + 冲突解决策略 |
| 多窗口 | `tauri.conf.json` 配 `windows[]`，页面间用 event 通信 |
| 自动更新 | `tauri-plugin-updater` |
| 全局快捷键 | `tauri-plugin-global-shortcut` |
| 托盘常驻 | `tauri-plugin-autostart` + `TrayIcon` |
| CI/CD | GitHub Actions：`typecheck` + `cargo check` + `tauri build` |
| 国际化 | `react-i18next`，文案抽离到 locale 文件 |

---

## 两套工程资产的关系（先看这个）

| | `.workspace/.norms/` | `.workbuddy/memory/` |
|---|---|---|
| 性质 | **规范**（纪律） | **记忆**（现状） |
| 回答 | 「代码该怎么写」 | 「这个项目实际长什么样」 |
| 内容 | 通用规则、红线、自检清单 | 技术栈实况、目录差异、踩过的坑、命令 |
| 面向 | 团队全体 + 所有 AI 会话 | AI 跨会话接手时的上下文 |
| 是否入库 | ✅ **必须进版本库** | ⚪ 通常忽略（各人记忆不同） |
| 冲突时 | 与代码冲突 → **先改规范再改代码** | 与规范冲突 → 以规范为准，同步更新记忆 |

一句话：**规范管「必须怎么做」，记忆管「这里实际是什么」**。

---

## 附录 A：工程规范模板（`.workspace/.norms/`）

§3 目录骨架里的 `.workspace/.norms/` 是**规范事实源**——AI 或开发者在仓库内干活前必读。以下是四份可直接落地的规范模板。

### A.0 为什么要有规范目录

| 问题 | 规范的解法 |
|---|---|
| AI 每次生成风格不一致 | 布局、命名、依赖、验证命令全部写死成硬规则 |
| 「改代码还是改规范」扯皮 | §A.0 总则第 0 条定死：先改规范再改代码 |
| 反复犯同样的错 | 把踩过的坑写进规范（如 `--ci` 不存在、`dist` 锁定） |
| 新人/新会话快速上手 | 只需读 `.norms/` 四份文件，不用读全部代码 |

### A.1 `.norms/README.md` — 总则

```markdown
# .norms —— 开发与协作规范

> 编码工具（AI / 人）在仓库内干活前必读本目录；
> 规范与代码冲突时，先改规范再改代码（规范也要走提交）。

| 文件 | 范围 |
|---|---|
| frontend.md | 前端开发规范 |
| backend.md | 后端开发规范 |
| git-commit.md | 提交协作规范 |

## 通用总则（前后端共同）

0. **先改规范再改代码**——规范冲突时以规范为准，规范过时则先更新规范。
1. **事实源优先**：能力可用性以注册表/类型定义为准，禁止只靠 prompt「宣称能做」。
2. **注释只写 WHY**：约束、反直觉、workaround；禁止叙述型注释（`// 获取用户`）。
3. **契约先行**：接口/事件/命令变更先改契约文档与类型，再改实现；事件只增不改。
4. **依赖入清单**：只在 `package.json` / `Cargo.toml` 增依赖；大依赖需说明理由。
5. **密钥红线**：密钥不进代码、不进聊天记录、不进提交。
6. **完成定义**：对应检查命令 0 error（前端 typecheck，后端 cargo check）。
7. **死代码即删**：确认无用就删，不留兼容空壳。
```

### A.2 `.norms/frontend.md` — 前端规范

```markdown
# 前端开发规范（React + TS + Vite + Tauri2）

> 事实源：本文件与仓库现状冲突时以仓库为准并回改本文件。

## 1. 技术栈约束

| 维度 | 选型 | 约束 |
|---|---|---|
| 框架 | React + TypeScript（strict + noUnusedLocals + noUnusedParameters） | typecheck 0 error 才算完成 |
| 桌面壳 | Tauri 2 | 路由必须 HashRouter |
| UI | antd v5 | 必须经 src/components/ui 封装，禁裸用 |
| 样式 | .scss 与 tsx 严格分离 | 颜色/尺寸只用 var(--color-*)，禁内联魔法数 |
| 图标 | lucide-react | 禁混用多套图标库 |
| 状态 | Redux Toolkit（仅全局 slice）+ 页面级 useState | 局部状态不加 Redux |
| 路由 | react-router-dom v7（createHashRouter） | 注册到 core/router |
| 路径别名 | @/* → src/* | tsconfig 与 vite.config 同步 |

## 2. 代码放哪里

| 内容 | 位置 |
|---|---|
| 页面 | pages/<module>/index.tsx + 并列 index.scss；复杂页拆 components/ |
| 通用 UI 组件 | components/ui/（从 index.ts 导出） |
| 业务组件 | components/<domain>/；页面私有组件放页面目录内 |
| 数据访问 | core/mapper/*.ts（SQL 全在 mapper 层） |
| 后端调用 | core/ipc/（禁组件裸 invoke） |
| 类型 | types/（枚举 core.d.ts，DB 行 database.d.ts） |
| 常量 | core/config/ |
| 工具函数 | utils/（禁 console.log 裸用） |

## 3. 数据层

- 建表语句唯一写在 core/db/（或 assets/sql/init.sql），mapper 内禁止 CREATE TABLE
- 占位符用 ?，参数走数组绑定（防注入）
- 时间统一 epoch 毫秒，ISO 在 mapper 层互转
- **DDL 变更红线**：ALTER TABLE 后 tsc 查不出占位符错位，
  必须人工核对每个 INSERT INTO 的三要素——
  列清单 / VALUES 的 ? 数量 / 参数数组长度，三者相等且顺序一致

## 4. 禁止（红线）

1. 裸用 antd 底层组件、混用无关图标库。
2. 在 components/ 写页面业务。
3. 组件直连 DB / 散落 SQL / 裸 invoke。
4. 内联样式魔法数颜色。
5. typecheck 未过就交付。
6. 静态 import { message } from 'antd'——必须走 useNotify()。
7. 表单输入框不设 autoComplete="off"。
8. 为根容器设 max-width + margin: 0 auto。
9. 组件内嵌颜色/像素的样式——一律走 tokens.scss 变量。

## 5. 交互与文案

- 所有 Input 必须显式 autoComplete="off"（禁浏览器自动填充高亮）。
- 全局消息统一 useNotify()（内部取 App.useApp() 的 message/notification/modal）。
- 静态 message 脱离 <App> 上下文会导致主题错位、定位被顶栏遮挡。
- 文案纯中文或纯英文缩写（ID/URL），禁「中文（English）」混排。
- hover 效果无位移/缩放。

## 6. 布局

- 一级页面根容器 width: 100%，禁 max-width + margin: 0 auto 居中限制。
- 卡片网格统一 repeat(auto-fill, minmax(260px, 1fr))。
- 侧栏固定列宽（如 220px），主区 1fr 占满剩余。
- 主题通过 html.light / html.dark 类切换，组件靠 CSS 变量自动适配。

## 7. 依赖与构建

- vite.config.ts 由维护者管理，业务代码不要改。
- 重型库必须动态 import() 懒加载 + types/shims.d.ts 补类型。
- AI 只负责把依赖登记进 package.json，绝不自行执行安装命令。

## 8. 提交前自检清单

- [ ] 新页面已在路由表注册；需进菜单已改菜单配置
- [ ] 组件/页面均有并列 .scss，tsx 中已 import
- [ ] 颜色全部走 var(--color-*)
- [ ] 根容器 width: 100%，无 max-width 居中限制
- [ ] UI 组件全部来自 components/ui，无裸 antd
- [ ] 数据访问走 core/mapper，无组件直写 SQL
- [ ] 类型分层正确
- [ ] 消息提示走 useNotify()，无静态 import { message }
- [ ] 表单输入框均设 autoComplete="off"
- [ ] 文案无「中文（English）」混排
- [ ] hover 无位移/缩放
- [ ] 改表结构时已核对所有 INSERT 三要素
- [ ] npm run typecheck EXIT 0，无错误无告警
```

### A.3 `.norms/backend.md` — 后端规范

```markdown
# 后端开发规范（Rust / Tauri2）

## 模块分层（src-tauri/src/）

| 位置 | 职责 |
|---|---|
| main.rs / lib.rs | 入口、命令注册（集中）、启动钩子 |
| <modules>/ | 业务模块（自建） |
| logging.rs | tracing 初始化 |
| fs_helper.rs | 文件读写助手 |
| net.rs | HTTP 封装 |
| db.rs | 数据库连接（引擎侧） |

## 架构纪律（不变量）

1. **消息序列闭环**：每条调用 id 必有结果；事件契约只增不改，破坏性变更升版本。
2. **终态铁律**：不挂死、不丢锁、不残留孤儿任务；长任务异步 + 可取消。
3. **能力事实源**：能力可用性由注册表决定，prompt 不能替代注册。
4. **插件必须注册**：Tauri 2 每个 .plugin() 都要在 Builder 链上显式注册，
   且 capabilities/default.json 也要声明权限，两者缺一不可。
5. **SQL 幂等**：所有 DDL 可重跑；SQL 集中在前端 mapper 层，
   Rust 侧直读 DB 仅限引擎内部。
6. **日志**：用 tracing，带关键 id 可排障；前端关键链路可经 log_frontend 透传到同一份日志。

## 工具链与自检

- 检查命令：cargo check（改动必过）；涉逻辑跑 cargo test。
- 禁止插件拼任意 shell（子命令白名单 + shell=false）。
- 异步任务必须有超时 + 兜底决策，禁止无限等待。

- [ ] cargo check / test 通过
- [ ] 命令与事件契约文档已同步
- [ ] 新增插件已注册 + 权限已声明
- [ ] 取消/超时路径有效、无孤儿任务
- [ ] SQL 变更幂等可重跑
```

### A.4 `.norms/git-commit.md` — 提交协作规范

```markdown
# 提交协作规范（编码工具 × 用户）

> 核心约定：编码工具（AI）负责改代码、写 commit 信息、执行 commit；
> push 一律由用户本人完成。

## 分工

| 动作 | 谁 |
|---|---|
| 改代码 / 自检 | 编码工具（typecheck / cargo check 先过） |
| 写 commit 信息 | 编码工具 |
| git commit | 编码工具（只提交本次相关文件） |
| git push | 用户本人（工具永不执行） |

## 提交纪律

1. **范围圈定**：只提交本次工作文件；用户自己的遗留改动不混入。
2. **先自检后提交**：前端过 typecheck，后端过 cargo check。
3. **不碰**：密钥/.env、二进制、node_modules、他人未提交改动。
4. 未跟踪文件先 git add 再提交。

## Commit 信息风格

    <type>(<scope>): <中文主题——一句话说清做了什么>

    - 要点 1（改了什么、为什么）
    - 要点 2
    - 验证：过了哪些检查

- type：feat / fix / refactor / chore / docs / test
- scope 用模块短名
- 验证结论必须写（过了什么检查、实测结果）
- 一个语义一个提交

## 红线

- 禁止 git reset --hard 到远端未同步状态、禁止改写已推送历史。
- 提交后报告：commit hash + 主题 + 「可以推送了」；遗留未提交改动逐项列明归属。
```

### A.5 落地方式

新建项目时把上面四份文件复制到 `.workspace/.norms/` 即可（内容可直接用，按项目实际调整技术栈行的版本号）。

建议把 `.workspace/` 加入 `.gitignore` 的**例外**，让规范进版本库：

```gitignore
# .gitignore
.workspace/*
!.workspace/.norms/
!.workspace/.norms/**
```

> 规范必须进仓库——它是团队和 AI 的共享契约，不进版本库等于不存在。

---

## 附录 B：AI 工作记忆模板（`.workbuddy/memory/`）

§3 目录骨架里的 `.workbuddy/memory/` 是 **AI 的跨会话记忆**——让 AI 在新会话接手时不必重新摸索上下文。

### B.1 两层结构与分工

| 文件 | 性质 | 写什么 | 维护方式 |
|---|---|---|---|
| `MEMORY.md` | **长期约定**（单一来源） | 项目技术栈、目录约定、命令、踩过的坑、协作模式 | 原地更新，保持精简（≤6KB） |
| `YYYY-MM-DD.md` | **每日日志**（追加式） | 当天做了什么、为什么这么做、验证结果 | 只追加，永不覆盖 |

> 分工原则：**约定进 MEMORY，过程进日志**。日志写「今天重构了 mapper 分层，tsc 通过」；MEMORY 写「数据访问统一走 mapper，组件禁直写 SQL」。

### B.2 `MEMORY.md` 模板

```markdown
# 项目记忆（长期约定）

> 单一来源。此文件写「始终成立的约定」，与 .workspace/.norms/ 规范不重复——
> 规范是纪律（该怎么做），记忆是现状（这个项目实际长什么样）。
> 超过 6KB 说明写多了，把过程性内容挪到每日日志。

## 技术栈
（实际版本、与文档默认值不同的点）

## 目录约定
（本项目特有的模块划分，与 §3 骨架的差异）

## 常用命令
| 场景 | 命令 |
|---|---|
| 前端门禁 | `pnpm typecheck` |
| 后端门禁 | `cd src-tauri && cargo check` |
| 启动 | `pnpm tauri` |

## 已踩过的坑
- （只记「不写下来一定会再踩」的，且带上解决方案）

## 协作约定
- 提交规范、push 归属、验证门禁的例外情况
```

### B.3 `YYYY-MM-DD.md` 日志模板

```markdown
# YYYY-MM-DD

## <任务主题>（commit hash）

**做了什么**：一句话说清改动
**为什么**：动机/背景（避免后来人重复调研）
**验证**：过了哪些检查（typecheck / cargo check / 实测结果）
**遗留**：未完成的部分与下一步
```

示例：

```markdown
# 2026-01-15

## 脚手架落地（a1b2c3d）

**做了什么**：按 Tauri2 脚手架方案建立目录骨架，补齐 UI 封装层与 IPC 封装
**为什么**：新项目起步，需要先把分层立住再写业务
**验证**：typecheck 0 error；cargo check 通过；tauri dev 窗口正常
**遗留**：数据层 mapper 尚未接入，等第一个实体确定后补
```

### B.4 写入纪律（给 AI）

| 时机 | 动作 |
|---|---|
| 完成任务后 | 向当日日志**追加**一段（带 commit hash） |
| 发现新约定/新坑 | 更新 `MEMORY.md`（原地改，保持精简） |
| 仅查资料、简单问答 | **不写**记忆 |
| 超过 30 天的日志 | 提炼进 `MEMORY.md` 后删除，保持目录干净 |

> 不记流水账：只记「有决策含量」的事。搜索结果、临时路径、工具报错不用记。

### B.5 是否进版本库

`.workbuddy/` 通常**加入 `.gitignore`**（各人 AI 的记忆内容互不相同，入库会产生冲突）：

```gitignore
# .gitignore
.workbuddy/
```

如果团队希望**记忆随仓库共享**（需要沉淀的决策让所有人/所有会话都看到），则反向配置：

```gitignore
.workbuddy/*
!.workbuddy/memory/
!.workbuddy/memory/**
```

> 建议：先按个人模式（忽略）起步；等 `MEMORY.md` 里沉淀出真正的团队约定，再把那部分内容提升进 `.workspace/.norms/`（规范进库、记忆不入库）。

---

**文档版本**：v1.4（补全 `.workbuddy/memory` AI 工作记忆模板）
**适用范围**：Tauri 2.x + React 19.x + TypeScript 5.x 桌面应用