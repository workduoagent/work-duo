# B17 交接 · CLI 接入 S1（协议与进程层）· 12-07 夜间窗口二

> 批次定义出处：`.workspace/.future/AgentStudio升级/CLI智能体接入方案.md` §6 S1（:557-586）+ §2 红线 7/8 + §4.2/§4.3/§4.3b + §7.1/§7.2。
> **状态上限（方案 §6 S1 原文口径）：S1 协议层落地，未接调用点。不写"CLI 接入完成"。**

## 执行方式与责任划分（要说清楚，别记成"子代理自己验过就算数"）

- 代码由本会话派出的**子代理** `agentId ad9db3a2c1623e34c` / `taskId add61d964caefa3c6` 写（22:54–23:47，170 次工具调用，5,724 万 token）。
- 它在 **23:47 撞到子代理最大轮次上限（150 轮）被强制中断**，状态 `failed`：代码与测试已写完，但**没来得及 commit、没写交接件、没跑真机握手**。
- 本会话（值守主会话）接手做的是**核验与收口**：编译、跑测试、独立变异自证、跑真机握手、写本文件与任务单四处同改。**验收数字全部是主会话实测的，不是子代理自述的。**

## 交付物

| 文件 | 行数/大小 | 内容 |
|---|---|---|
| `src-tauri/src/agent/cli/mod.rs` | 22 | 目录说明 + 两个 `#[allow(dead_code)]`（S1 无调用点，B18 接线后删）；刻意不做 `pub use` 再导出、刻意不建 `CliAgentConfig`（数据源是 v54 的 `agent_info.cli_config`，属 B18） |
| `src-tauri/src/agent/cli/process.rs` | 781 | 子进程 + 三管道 + `kill_on_drop` + `CREATE_NO_WINDOW` + 256KB 环形 stderr 缓冲 + 复用 `script_cancel::kill_process_tree` + stdin EOF 即关停信号 |
| `src-tauri/src/agent/cli/acp.rs` | 3,161（实现 1,903 / `#[cfg(test)]` 1,258，**50 条用例**） | 分帧（粘包/半行/字符串内花括号/超限）、`AcpRouter`（id 自增、`HashMap<id,oneshot>`、**通知先于后续响应应用**、close 清pending）、反向请求上抛、**D1 四道闸门**、v1/v2 双形状、终端配额上限、探测双向确认 |
| `src-tauri/tests/fixtures/fake_acp_agent.mjs` | 22KB | 假 ACP agent（只当数据文件，未新建 test target）：`--protocol=` 切 v1/v2、`protocolVersion` 非数字回 -32602（与真机同行为）、覆盖流式 update / tool_call / request_permission / usage_update / 崩溃 |
| `src-tauri/src/agent/mod.rs` | +1 行 | 只有 `pub mod cli;` |

**边界自查（实测）**：`git status --porcelain` 只出现上表五项；`Cargo.toml` 未改（零新增 crate）；`types.rs` / `config_loader.rs` / `runtime.rs` / `src/assets/sql/**` / `mcp_server.rs` / `agent/hitl/**` / 任何 `src/**` 前端文件**均未触碰**。

## 验收命令与真实输出（主会话 23:47–23:53 实测）

1. `cargo test --lib` → `test result: ok. 422 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 3.05s`
   （基线 373 → **423 条**：新增 50 条，其中 1 条 `#[ignore]` 是 live 档，故 passed 422）
2. `cargo check --all-targets` → `Checking work-duo v0.0.1 … Finished dev profile in 5.17s`，输出里 **`^warning` 计数 = 0**（零新增 warning，`#[allow(dead_code)]` 只加在两个尚未接线的模块上）
3. **真机握手（B17 验收里子代理没跑成的那一条，主会话补跑）**：
   `cargo test --lib -- --ignored --nocapture live_cli_initialize_handshake` → `1 passed`，对象本机 `qoderclicn`（1.1.104，实测路径 `/d/Node/node_global/qoderclicn`），原样应答：
   - `protocolVersion = 1`（**真机是 v1**，故 §4.3b 的 v1 分支不是纸面兼容）
   - `agentInfo = {name:"qoder-cli-cn", title:"Qoder CLI CN", version:"1.1.104"}`
   - `agentCapabilities = {"_meta":{"qoder":{"promptQueueing":true}},"loadSession":true,"mcpCapabilities":{"http":true,"sse":true},"promptCapabilities":{"embeddedContext":true,"image":true},"sessionCapabilities":{"additionalDirectories":{},"close":{},"delete":{},"fork":{},"list":{},"resume":{}}}`
   - `authMethods = [{"description":"Use your existing qoderclicn login for this agent. If needed, sign in from qoderclicn first.","id":"qoderclicn-login","name":"Use qoderclicn login"}]`
   - 由能力推得的 `resume_strategy = SessionLoadV1`（**按 `agentCapabilities` 分支，不按厂商名**——§4.6 的纪律）
   ⇒ B19 的授权面有真实 `authMethods` 可接（`authenticate("qoderclicn-login")`），不是只能走引导卡退化路径。
4. **D1 闸门的独立变异自证（主会话自己做，不信子代理的"已自证"）**：
   - 闸门③：把 `if self.execute_grants == 0` 改成 `… == 0 && false` → `cargo test --lib d1_gate_3` → **`0 passed; 6 failed`**（六条 gate-3 用例全红，含"第二次 create 仍要 permission"和"allow_always 不开白名单"）；
   - 闸门④：把 `has_parent_component(..)` 与 `!resolved.starts_with(&base)` 两道判据同时短路 → `cargo test --lib d1_gate_4` → **`0 passed; 2 failed`**（词法上跳 + 端到端越界两种形状都失守）；
   - 两处变异均已还原（还原后 `grep -c "&& false" acp.rs` = 0），还原后全量再跑 → 422 passed / 0 failed。
   ⇒ 护栏一（"D1 闸门自身的有效性不许靠代答放行"）到此是**用两档对照满足的**：正常档绿、破坏档红，没有靠批准卡过关。
5. 前端零改动自证：`npx tsc --noEmit` → 无输出（0 error）；`npx vitest run` → `Test Files 30 passed (30)` / `Tests 310 passed (310)`，与 B14 收口值逐位相同。

## 方案文本与实况的偏离（按"是什么/为什么/怎么做/可逆性"四条记账）

1. **测试放 in-crate，不新建 `src-tauri/tests/` test target**（方案 §6 S1 原写 `cargo test acp` + tests 目录）。
   是什么：`.mjs` 只当数据文件放 `src-tauri/tests/fixtures/`，50 条用例全在 `#[cfg(test)]`。
   为什么：新建 integration target 多一次完整链接（target 现 27G），且 in-crate 天然进现有 `cargo test --lib` 门禁，不改五条门禁跑法。
   怎么做：`cargo test --lib d1_gate_` / `-- --ignored` 筛选。可逆：要拆 target 只需把 tests 模块搬走。
2. **`CliAgentConfig` 本批不建**（§3.2 模块表给它留了位置）。为什么：它的数据源是 v54 的 `agent_info.cli_config` 列，S1 建了就是一个读不到数据的空壳，还会让 B18 误以为已就绪。怎么做：`cli/mod.rs` 头注释写明"请由 B18 在此处落地"。可逆：加 struct 即可。
3. **真机握手对象是 `qoderclicn --acp`，不是方案 §6 S1 验收原写的 claude-agent-acp**——本机没装 claude（12-07 19:1x 实测 PATH 只有 1 个 CLI），方案 v3 已把这条改成 qoderclicn，本批按 v3 执行。
4. **一处方案没写的实现选择**：`decide_fs_read` 对**词法 `..`** 直接拒（即使 resolve 后仍在 cwd 内也拒），再叠 resolve+前缀比对。为什么：Windows 上符号链接叠 `..` 的 canonicalize 结果与直觉不符，宁可严。代价：`a/../b` 这种仍在界内的路径也被拒。可逆：删掉第一段判据即可放宽。

## 未覆盖（诚实计数，不当通过）

1. **`authMethods` 的 `authenticate("qoderclicn-login")` 实际调用未做**——握手回显已拿到，但"走通授权"属 §4.4 授权面 = **B19** 的验收对象。S1 只把方法层建好。
2. **其余 9 个 CLI 的形状差异未覆盖**（本机只装了 `qoderclicn`）。v1/v2 两形状靠 fixture 覆盖，跨厂商差异今晚拿不到，按单内规矩记未覆盖，不硬凑勾。
3. `live_cli_*` 用例带 `#[ignore]`（依赖本机登录态与 PATH），不进 CI 常规跑；今晚主会话手工跑过一次并留了原样输出（上面第 3 条）。

## 给 B18 的接口事实（只写已存在的，不替 B18 设计）

- `cli::process`：`AgentProcess::spawn(&spec)`；`spec` 由测试内的 `live_cli_spec()` 构造（读 PATH 上的 npm 包装脚本取 .js 入口）——**B18 若要把解析链正式化，那是 §4.1 `registry.rs` = B19 的地盘**，别在 B18 里建条目库。
- `cli::acp`：`AcpRouter::new(inbound_tx)` / `next_id()` / `register(&id)` / `abandon(&id)` / `ingest(frame)` / `close()`；`decode_frame` / `LineSplitter`（`push`/`finish`/`overflow_bytes`/`dropped_frames`）；反向请求 `IncomingRequest` + `PendingPermission`；`Verdict::{Allow,Deny}`；`decide_*` 系列是 D1 闸门的唯一入口，B18 接旁路时**必须经过它**（`terminal/create` 每次必问、批准只覆盖本次、不写 host_grant）。
- 能力常量：`V1_STOP_REASONS`（v1 是闭集、v2 开集）、`PROTOCOL_VERSION_V1/V2`、`OFFERED_PROTOCOL_VERSION=2`、`HANDSHAKE_TIMEOUT=30s`、`MAX_FRAME_BYTES=8MB`、`TERMINAL_DEFAULT_OUTPUT_BYTES=4MB`、`MAX_LIVE_TERMINALS=16`、`MAX_UNRELEASED_TERMINALS=64`。
- B18 要动的三处 M1 交点（实测现值）：`agent/types.rs:211` 的 `AgentRuntimeConfig`、`agent/engine/config_loader.rs:117-142`（SELECT 段）+ 构造点 `:907`、`agent/engine/runtime.rs:432` 的旁路插入点；SCHEMA_VERSION 实测 `PRAGMA user_version = 53`（dev 库）⇒ **v54 号位成立**。
- `cli/mod.rs` 上那两个 `#[allow(dead_code)]` 在 B18 接线后请删掉；`CliAgentConfig` 由 B18 建。

## 建议 B18 收口判据（本单 B18 行之上补一条）

`fake_acp_agent` 已能验"无 authMethods 的退化路径"与崩溃（`crash_during_prompt_surfaces_as_closed_peer_not_hang` 已过），B18 的完整 `run_agent_task` 跑通可直接复用该 fixture，不必等新条目库。
