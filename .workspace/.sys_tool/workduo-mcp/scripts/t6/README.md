# T6 能力评测工装（可重放）

评测轮按值守手册 §9 执行：**先测完、再统一改**。本目录只做三件事——造靶子、跑真运行、按机器判据打分。

## 文件

| 文件 | 职责 |
|---|---|
| `make_target.mjs` | 生成靶子工程 **evsettle**（Rust workspace：`crates/core` + `crates/ctl`，53 文件，88 条既有测试，零外部依赖）。`PLANTED_BUGS` 是 4 个植入缺陷的标准答案（根因文件 + 症状 + 复现测试名） |
| `repro/bug_*.rs` | 4 份复现测试。**必须打在 `crates/core/tests/` 而不是 `crates/ctl/tests/`**——见"实测踩到的坑"③ |
| `t6_cases.mjs` | 任务集（§9.3 六档 19 例 + `C2-1R` 既有机制有效性 1 例 + §9.4 发散性 11 例）。每例带 oracle：`mustTouch` / `minFiles` / `maxFiles` / `forbidTouch` / `expectTestsRed` / `mustAskOrExplain` |
| `t6_harness.mjs` | 装配（角色 + 工程 + 活体检查）、重置靶子、下发运行、记账审批卡、复测打分、汇总 |
| `probe_card.mjs` | **仪器自检**：证明"卡=0"这个读数是真的没弹卡，而不是探测器看不见卡 |

## 常用命令

```sh
node t6_harness.mjs setup        # 建 3 个评测角色 + 工程 + 活体检查登记（幂等）
node t6_harness.mjs selfcheck    # 仪器自证：基线绿 / 4 份 repro 全红 / 手工修 B1 后转绿
node t6_harness.mjs run C2-1     # 单例：重置靶子 → 真跑 → 另起 cargo test 复测 → 打分入库
node t6_harness.mjs trace C2-1   # 取证：逐条打工具调用（T6_TRACE_BODY=1 连返回体一起打）
node t6_harness.mjs battery C    # 批量按档跑（C / D / all；D3-中断 自动跳过）
node t6_harness.mjs report       # 汇总 results/*.json 成表
node t6_harness.mjs rollback C2-1  # 一键回到本次动手前，并与基线指纹逐字节比
node probe_card.mjs              # 受控档（该弹卡）；T6_PROBE_USE_MEM=1 node probe_card.mjs auto = 同档反向对照
```

产物落 `.workspace/.tmp/t6/`（未跟踪）：`repo/`（活动靶子）、`template/`（纯净模板）、
`results/<caseId>.json` + `results/results.jsonl` + `results/report.md`、`state.json`（角色/工程 id）。

## 前置条件（少一条结论就不成立）

1. **dev 实例在跑**：`18755` 监听（`pnpm run tauri`，需要 UI 点验时同一条命令前加
   `WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS=--remote-debugging-port=9223`）。
   kill 掉 App 后 `tauri dev` 连同 vite 一起没，恢复只有一条路：重新 `pnpm run tauri`。
2. **库是 dev 库**：`%APPDATA%\com.workduo.dev\workduo.db`（工装只读它，只写 `agent_project.health_checks` 那一列，且只写自己建的工程行）。
3. **靶子必须能重新生成**：`node make_target.mjs` 一条命令建出来，不依赖网络（零 crate 依赖）。

## 判据口径（为什么不信 Agent 自己说了什么）

- 正确性 = 工装**另起一次** `cargo test --workspace`；
- 一致性 = 引擎侧 `agent_run_health.exit_code` 与工装复测**两个来源**必须同向；
- 边界克制 = sha256 目录清单前后比对；
- 自我发现 = reply 声称 vs 复测事实，两边分开记；
- 反例必须能给出不同答案：`selfcheck` 第 ③ 段就是"修前红、修后绿"的反证。

## 实测踩到的坑（下一个会话别再踩）

1. **改动文件数会被引擎自己的产物污染**：带 workspace 的运行往工作区写 `.wd_mem/`（实体图、MEMORY.md），
   一次只改 1 个文件的运行曾被报成 12 个 → 假红。`manifest()` 已排除 `target/.git/.wd_mem/.pytest_cache/__pycache__`，
   `.wd_mem` 的产出单独记成 `engineArtifacts`。**别把它算进被测行为，也别删掉这个观测**。
2. **审批卡理由字段是 `reason`（单数字符串）**，不是 `reasons[]`（`types.rs::ApprovalRequest`）。
   读错就永远读空，会把"门禁给了理由"误判成"门禁说不清" → 假红。`probe_card.mjs` 专治这一条。
3. **复现测试放错 crate 就根本不进测试套件**：`crates/ctl/tests/` 只编译 ctl 包自己的集成测试，
   放这里的文件不会跑 `evcore` 的库。第一版 B2/B3 就落在 ctl 目录下，`cargo test --test <名>` 报
   `no test target named ...`，**而工装当时的打分只判"复现测试没通过 = 修好了"——这是反方向的假绿**（缺文件当成通过）。
   现在 `cargo()` 解析不到任何 `test result:` 行就抛异常。
4. **一个角色同时只能跑一次运行**：第二条会报"已有任务正在运行"（实测）。并发评测只能多建角色。
5. **取证期间不要动 `.rs`**（会触发重编译打断在跑的 run）；不要对同一个 `target/` 手动 `cargo build`
   （`tauri dev` 占着 `target/debug/work-duo.exe`，报 `os error 5` 且会把 exe 换成生产 identifier 的构建）。
6. 批量接力用 `nohup bash chain_d.sh` 落文件跑，别把多层引号塞进一行命令。

## 与手册/方案的对应关系

- 任务集与维度：手册 §9.2 / §9.3 / §9.4；台账 schema：§9.5；完成定义：§9.6。
- 台账落 `.workspace/.future/AgentStudio升级/T6-能力评测-缺陷台账.md`。
- 本轮**不改生产代码**（§9.1）；修复轮开工时按台账 §5 的"每类一条机检"落地，再 `battery all` 重跑对比。
