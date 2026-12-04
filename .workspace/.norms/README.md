# .norms —— 开发与协作规范

> 编码工具（AI / 人）在仓库内干活前必读本目录；规范与代码冲突时，**先改规范再改代码**（规范也要走提交）。

| 文件 | 范围 |
|---|---|
| [frontend.md](./frontend.md) | 前端开发规范（React 19 + TS + Vite + Tauri 插件面） |
| [backend.md](./backend.md) | 后端开发规范（Rust / Tauri2 引擎、DB 与命令契约） |
| [git-commit.md](./git-commit.md) | 提交协作规范（**编码工具只 commit、由用户本人 push**） |

## 目录归位（`.workspace/` 下写文件前先对这张表）

| 目录 | 放什么 | 不放什么 |
|---|---|---|
| `.workspace/.qbot/` | **当日唯一任务单**：`模板.md` + `task_<yyyy-MM-dd>.md`（任务明细、批次状态、实况登记、收工登记全在这一份里） | 方案正文、测试数据、台账；**不要为同一天再开第二份值守件** |
| `.workspace/.future/<项目名>/` | **内容件**：升级方案、缺陷台账、专项审计、阶段交接（如 `AgentStudio升级方案-v1.md`、`T6-能力评测-缺陷台账.md`） | 逐日值守件 / 任务单（那是 `.qbot/` 的） |
| `.workspace/.memory/` | 长期记忆与收工流水：`CURRENT.md`、`MEMORY.md`、`<yyyy-MM-dd>.md`、`archive/` | 任务明细（只在此记结论与遗留） |
| `.workspace/.sys_tool/` | 自测工装与脚本（含 `workduo-mcp/scripts/`，评测工装在 `scripts/t6/`） | 业务代码 |
| `.workspace/.tmp/` | 一次性现场（靶子仓库、运行产物、探针状态），**已进 `.gitignore`，不提交** | 任何要留档的结论 |

规则：跨目录引用一律用相对链接并在提交前跑一次断链检查；同一事实只在一个文件里成立，
其余位置只放指路句（值守件登记状态、内容件写正文、任务单写执行口径）。

## 通用总则（前后端共同）

1. **事实源优先**：工具可用性以注册表为准（前端 mapper / Rust ToolRegistry），禁止只靠 prompt「宣称能做」。
2. **注释只写 WHY**：约束、反直觉、workaround；禁止叙述型注释（`// 获取用户`）。
3. **契约先行**：接口/事件/命令变更先改契约文档与类型，再改实现；事件只增不改，破坏性变更升版本。
4. **依赖入清单**：只在 `package.json` / `Cargo.toml` 增依赖；大依赖需说明理由。
5. **密钥红线**：密钥不进代码、不进聊天记录、不进提交。
6. **完成定义**：对应检查命令 0 error（前端 `npm run typecheck`，Rust `cargo check`，涉测改动跑测试）。
7. **死代码即删**：确认无用就删，不留兼容空壳。
8. **命令里不内联带 `>` 的文本**：改 markdown / 写含引用块或多层引号的内容，一律落成脚本文件再执行；
   否则 Git Bash 会把 `>` 当输出重定向，在仓库里凭空生成以中文句子命名的 0 字节文件（2026-12-04 实测踩过 5 个）。
   机检：`npm run check:hygiene`（`scripts/check_root_hygiene.mjs`，已反向验证：造一个该类文件即红）。
