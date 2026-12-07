# 交接件 · 12-07 值守窗口二 · B18-A（数据层与迁移）

## 0. 状态（上限口径）

**B18-A 数据层落地（v54 迁移三步 + Rust 三处读写），旁路与落库未做（归 B18-B）。**
`runtime.rs` 旁路、`translator.rs`、`session_runner.rs` 一行未动；
迁移**未对任何真库执行**（dev 库实测仍 `user_version=53`，见 §5 第 6 条）。
用户界面此时仍然接不出 CLI 智能体，不许写"CLI 接入可用"（§6 S2 状态上限）。

提交两笔（未 push，推送归主会话）：

| commit | 语义 | 文件 |
|---|---|---|
| `8b59c62` | v54 迁移本体 + ddl 用例 | `updater.sql` / `init.sql` / `ddl-contract.test.ts` |
| `bcb72ad` | Rust 数据层 | `types.rs` / `engine/config_loader.rs` / `agent/cli/mod.rs` |

## 1. 文件清单与行数（改后实测）

| 文件 | 行数 | 净增/删（git numstat 实取） | 改动 |
|---|---|---|---|
| `src/assets/sql/updater.sql` | 926 | +14 | 末段 v54 段头 + 两条 ALTER（:914 起） |
| `src/assets/sql/init.sql` | 1026 | +10/-1 | `:5` SCHEMA_VERSION 53→54；`agent_info` 建表加两列（:266/:267） |
| `src/assets/sql/ddl-contract.test.ts` | 982 | +53/-1 | `:326` 字面量 `'53'→'54'`；新增 v54 用例（:940 起） |
| `src-tauri/src/agent/types.rs` | 592 | +47/-0 | `RuntimeKind` 枚举（:213）+ 两个新字段（:262/:270） |
| `src-tauri/src/agent/engine/config_loader.rs` | 1151 | +184/-14 | `empty_llm_fields()`（:66）、`read_runtime_shape()`（:94）、读列（:250）、装配（:1009）、4 条单测 |
| `src-tauri/src/agent/cli/mod.rs` | 158 | +144/-8 | `CliAgentConfig`（:37）/ `CliSessionDefaults`（:70）/ `CliLastHandshake`（:82）+ 3 条单测 |

号位取 v54 的依据（开工实测，非照抄登记）：`init.sql:5` 改前 = 53、
`updater.sql` 末段 = v53（B08 的 `models.api_protocol`）、dev 库 `PRAGMA user_version = 53`
⇒ 54 未被占，与 B17 交接件一致。

## 2. 验收命令与真实输出

### 2.1 `cargo test --lib`（≥422 基线）

```
$ cd src-tauri && cargo test --lib 2>&1 | tail -5
test agent::cli::acp::tests::sticky_and_malformed_lines_survive_without_killing_session ... ok

test result: ok. 429 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 3.08s
```

422 → **429**（+7）。新测试名（`cargo test --lib -- --list` 实取）：

```
agent::cli::tests::cli_config_reads_the_documented_camel_case_shape
agent::cli::tests::partial_entry_config_keeps_empty_not_broken
agent::cli::tests::snake_case_keys_are_not_silently_accepted
agent::engine::config_loader::tests::cli_agent_without_model_cannot_issue_a_request
agent::engine::config_loader::tests::runtime_kind_parse_only_upgrades_on_exact_cli
agent::engine::config_loader::tests::v54_columns_read_as_llm_for_legacy_and_cli_for_new_rows
agent::engine::config_loader::tests::broken_cli_config_never_panics_and_never_downgrades_the_kind
```

### 2.2 `cargo check --all-targets`

```
$ touch src/agent/types.rs src/agent/cli/mod.rs src/agent/engine/config_loader.rs   # 防缓存假绿
$ cargo check --all-targets 2>&1 | tee /tmp/c.txt | tail -3
    Checking work-duo v0.0.1 (E:\Codes\ABC\work-duo\src-tauri)
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 3.79s
$ grep -c '^warning' /tmp/c.txt ; grep -c '^error' /tmp/c.txt
0
0
```

**中途出现过一次 warning，是真实反馈不是噪音**：`types.rs:261 fields runtime_kind and
cli_config are never read`——本棒只落"读得出来"，读的人是 B18-B。按仓库既有先例
（同 struct 的 `plugin_tools` 带 `#[allow(dead_code)] // P2 runtime.rs 读取`）加字段级豁免并点名 B18-B。
**不许为了消 warning 加 `pub use`**（crate 根 `mod agent;` 是私有模块，再导出只会变 `unused_imports`）。

### 2.3 vitest 新用例「先红后绿」（三次实跑，逐次红在不同断言上）

红①（只改测试文件，`init.sql` / `updater.sql` 未动）：

```
FAIL ... > v46：SCHEMA_VERSION 与 updater.sql 末段版本号一致
AssertionError: init.sql 没有 SCHEMA_VERSION 标记: expected '53' to be '54'
FAIL ... > v54：agent_info 的 runtime_kind / cli_config 存量库重放补列，两路同形，默认 llm 非空串
AssertionError: init.sql 的 agent_info 缺 runtime_kind 列: expected undefined to be truthy
      Tests  2 failed | 28 passed (30)
```

红②（补 `init.sql` 两列，`updater.sql` 段未写）——断言**前进到下一档**，说明前一档已被满足：

```
FAIL ... > v46：SCHEMA_VERSION 与 updater.sql 末段版本号一致
FAIL ... > v54：agent_info 的 runtime_kind / cli_config 存量库重放补列，两路同形，默认 llm 非空串
AssertionError: updater.sql 缺 v54 的 agent_info ADD COLUMN 段（两列各一条）: expected +0 to be 2
      Tests  2 failed | 28 passed (30)
```

绿（补齐 `updater.sql` v54 段）：

```
$ npx vitest run src/assets/sql/ddl-contract.test.ts 2>&1 | tail -8
 ✓ src/assets/sql/ddl-contract.test.ts (30 tests) 156ms
 Test Files  1 passed (1)
      Tests  30 passed (30)
```

基线 29 → 30（净增 1 条 v54 用例）。

全量套件顺带跑一次（确认迁移改动没牵连别的用例）：

```
$ npx vitest run 2>&1 | tail -6
 Test Files  30 passed (30)
      Tests  311 passed (311)
```

B17 交接件记的基线是 310 ⇒ **311 = 310 + 本棒的 1 条**，无回归。

### 2.4 `npx tsc --noEmit`

```
$ npx tsc --noEmit ; echo "tsc-exit=$?"
tsc-exit=0
```

0 error，与 B14 归位后的基线同值（前端零改动自证；本棒只动 `src/assets/sql/**` 三个迁移本体）。

### 2.5 迁移脚本在真库副本上的静态自查

原库 `%APPDATA%\com.workduo.dev\workduo.db` **只读**（另用 `{readOnly:true}` 复验：
`user_version=53`、两列不存在、mtime 仍是 19:11 未变）。副本 + 脚本落
`C:\Users\Administrator\AppData\Local\Temp\wd-v54-probe\`（`copy.db` / `copy.db-wal` / `copy.db-shm` / `probe_v54.mjs`）。

```
$ node probe_v54.mjs ./copy.db
updater 末段版本: v54
v54 段 ALTER 条数: 2
  语句: ALTER TABLE agent_info ADD COLUMN runtime_kind TEXT NOT NULL DEFAULT 'llm';
  语句: ALTER TABLE agent_info ADD COLUMN cli_config TEXT;
A1 副本 user_version（迁移前）: 53
A2 副本 agent_info 行数（迁移前）: 17
A3 迁移前两列在不在: false / false
A4 重放第二遍仍按 duplicate column 安全跳过: true
A5 迁移后行数不变: 17 (前 17) ⇒ OK
A6 迁移后两列定义: cli_config type=TEXT notnull=0 dflt=null | runtime_kind type=TEXT notnull=1 dflt="'llm'"
A7 存量行 runtime_kind 全部为 llm（异常行数）: 0
A8 存量行 cli_config 全为 NULL: 17/17
A9 省略两列的新行吃到 DEFAULT: runtime_kind="llm" cli_config=null
A10 回滚后行数仍等于迁移后: OK
A11 含新列的 SELECT 可执行（前 3 行形态）: d5eca5b6-…:llm,4d4b1033-…:llm,f4d99fa7-…:llm
B1 init.sql 的两列定义: cli_config type=TEXT notnull=0 dflt=null | runtime_kind type=TEXT notnull=1 dflt="'llm'"
B2 破坏档（DEFAULT 空串 + cli_config NOT NULL）定义: cli_config type=TEXT notnull=1 dflt="'{}'" | runtime_kind type=TEXT notnull=1 dflt="''"
B3 两路同形断言是否变红（应为 true）: true
```

A4 那条是对 `SqlService.updateTables:157` 幂等兜底（`duplicate column name` 安全跳过）的现场核对。
B1~B3 是反例档：**若把"两路同形"写成只比列名存在，这一档就抓不到**（实测 dflt/notnull 两项都能被 `toEqual` 比出来）。

### 2.6 边界自查

```
$ git status --porcelain        （两笔提交之前）
 M src-tauri/src/agent/cli/mod.rs
 M src-tauri/src/agent/engine/config_loader.rs
 M src-tauri/src/agent/types.rs
 M src/assets/sql/ddl-contract.test.ts
 M src/assets/sql/init.sql
 M src/assets/sql/updater.sql
```

六个文件 = 任务书指定的四个改动面（迁移三件套算一项）。未碰
`runtime.rs` / `cli/acp.rs` / `cli/process.rs` 实现体 / `mcp_server.rs` / `commands.rs` / `agent/hitl/**` /
任何 `src/**` 非 SQL 文件 / `Cargo.toml`；`call_llm` / `call_llm_stream` 签名与错误文案零改动。
`git status --porcelain` 在两笔提交后现值只有一项：`?? .workspace/.qbot/handoff_1207_B18A.md`（本件）。
提交前扫过 diff：`api_key|secret|token|password|bearer|sk-|AKIA|ghp_|BEGIN …KEY` 命中 2 行，
全是 `cli_agent_without_model_cannot_issue_a_request` 里的空串断言，无凭据值。

## 3. 与方案文本的偏离（四条口径）

### 偏离 1：`cli_config` 读侧要求"必须是 JSON 对象"（方案未写）

- **是什么**：方案只说"`serde_json::Value` → 强类型"。实测发现 `serde_json::from_str::<CliAgentConfig>("[]")`
  **能成功**——派生的 `Deserialize` 接受序列表示，空数组被读成"字段全是默认值的一份配置"。
- **为什么**：那样一来一列写坏的 `cli_config` 会被读成"配过了、只是全空"，
  用侧彻底分不出「没配」与「配坏」；而 §4.6 的旁路恰恰要靠 `Cli + None` 这个组合显式报错。
- **怎么做**：`read_runtime_shape` 先 `from_str::<Value>` 并要求 `Object`，非对象 warn 点名拿到的类型后落 None；
  `[]` / `[{...}]` / `"str"` / `null` / 字段类型不符 五档都进了用例。
- **可逆性**：完全可逆。若 B18-B 认为该容忍数组，删掉那层 Value 判定即可（用例同步改）。

### 偏离 2：`read_runtime_shape` 是方案里没有的抽函数

- **是什么**：方案 §4.6 只说"config_loader 读新列填充新字段"。本棒把判定抽成纯函数（同文件 :94）。
- **为什么**：`load_config` 需要 `AppHandle` + 连接池，in-crate 起不来（本仓无 `[dev-dependencies]`、
  无 test target，B17 交接件已订）；而真正要钉的是容错口径，不是那次 SQL。
- **怎么做**：`load_config` 里只剩 `read_runtime_shape(agent_id, get_str(..), get_str(..))` 一行调用 + 装配。
  顺带把 `llm_id` 为空的两处重复字面量五元组收进 `empty_llm_fields()`（:66），
  这样 §4.6 v3 第 ② 条要求的那条单测才有"一处定义"可钉。
- **可逆性**：可内联回 `load_config`，代价是那 4 条单测失去对象。

### 偏离 3：`env` / `agentCapabilities` 留 JSON 原文（方案给了具体形状）

- **是什么**：§3.3 的示例把 `env` 画成 `{}`、`agentCapabilities` 画成
  `{loadSession, sessionCapabilities:[…]}`。本棒类型里这两个字段是 `serde_json::Map<String,Value>` / `Value`。
- **为什么**：写侧是 B19 的 `registry.rs`（缓存 initialize 原始应答），读本侧是 B18-B 的 session_runner；
  §3.3 那张表本身是**示例**（原文标注"它是示例、不是预置值"），而 §4.1 明说各家形状不一
  （`sessionCapabilities` 有数组也有对象）。本层替它归一 = 预测 B19 的写入形状，猜错就丢数据。
- **怎么做**：类型上留原文位；`CliLastHandshake` 的 `protocol_version` / `ok_at` 用 `Option`
  （仓库既有约定：v49 用例"三个可空字段各自留 NULL：未知不许压成 0 或空块"）。
  能力判定的 helper 归 B18-B 放在 session_runner——**它才知道分支语义**，本棒刻意不预测。
- **可逆性**：加字段/改窄类型都只影响读侧，`cli_config` 列内容不动。

### 决定（不是偏离）：`runtime_kind` 不建索引

方案没要求，但值得记一句：init.sql 里**不许**出现依赖新列的索引——
`ddl-contract` 的"升级路径闸门"用例（:848）专为此存在，v51 真踩过迁移卡死。
若 B19/B20 要按形态过滤列表，请把索引写进 `updater.sql` 的 ALTER **之后**。

### 替用户做的决定 + 可逆性

1. **坏 `cli_config` 不返回 Err、只 warn + None**（方案没写）。可逆：改成 Err 只需替换一处 match。
   理由：一列脏数据不该让整条会话读不出来；异常由 B18-B 在真正需要它的地方显式报。
2. **`cli_config` 只要非空就解析，与 `runtime_kind` 取值无关**（方案没写）。可逆：加一行 `if kind == Cli` 即可。
   理由：那一列内容独立于开关，把角色 LLM→CLI→LLM 来回切时读侧不该判定"这份配置不算数"。
3. **B17 留的两个 `#[allow(dead_code)]`（`cli/acp.rs`、`cli/process.rs`）本棒不删**（任务书允许"若仍未被调用点使用就留着"）。
   事实依据：本棒落的 `CliAgentConfig` 是数据类型，不调用那两个模块；第一个消费方是 B18-B 的 session_runner。

## 4. 未覆盖清单（照实数，勿当已做）

1. **v54 迁移未对真库执行**：dev 库仍 53。整库备份 → 启动自跑 → `PRAGMA user_version=54` 实测归值守主会话
   （本单落地差异第 8 条护栏二 + 任务书硬约束）。**副本上已跑通**（§2.5），不等价于真库跑过。
2. **`runtime.rs:432` 旁路未接** ⇒ `AgentRuntimeConfig.runtime_kind` 目前没有生产读方（带字段级豁免）。
3. **`translator.rs` / `session_runner.rs` / `registry.rs` / `auth.rs` 未建**（归 B18-B / B19）。
4. **D1 闸门未接上调用链**："连发两次 terminal/create 弹两次卡"的现场证据要等 B18-B 接旁路后才可能取。
5. **fake agent 完整跑通一次 `run_agent_task` 未做**（同上，属 B18-B 验收）。
6. **`agent_conversation_round.tokens` 置 0、`raw_messages_json` 适配未做**（§3.3 末段 + §4.5 末行，归 B18-B）。
7. **`cli_config` 的写入路径尚不存在**：Rust 侧只读、前端 mapper 归 B20 ⇒ 今晚没人能真造出一行 `runtime_kind='cli'`。
8. **跨棒事实未验**：`lastHandshake` 的真实键名要等 B19 落 `registry.rs` 后回头核对本棒的 `CliLastHandshake` 字段名。

## 5. 给 B18-B 的事实（只写已存在的）

**新列（v54，实测定义来自 §2.5 A6）**

- `agent_info.runtime_kind` `TEXT NOT NULL DEFAULT 'llm'`，取值词表 `llm` / `cli`（与 `RuntimeKind::as_str()` 同一套字面量，有单测钉住）。
- `agent_info.cli_config` `TEXT`（可空、无默认），存 JSON 对象原文。

**`AgentRuntimeConfig` 新字段（`src-tauri/src/agent/types.rs`）**

- `:213 pub enum RuntimeKind { #[default] Llm, Cli }`；`:227 parse`（**只有精确 `cli` 才升档**，其余含空串落 Llm）、`:235 as_str`。
- `:262 pub runtime_kind: RuntimeKind` / `:270 pub cli_config: Option<CliAgentConfig>`（均带 `#[allow(dead_code)]`，**接线后请删豁免**）。

**`config_loader` 读列位置**

- `:250` `let (runtime_kind, cli_config) = read_runtime_shape(agent_id, &get_str(&row,"runtime_kind"), &get_str(&row,"cli_config"))`，
  紧跟 B08 的 `api_protocol` 那段（SELECT 仍是 `SELECT * FROM agent_info`，新列无需改语句）。
- `:1009/:1010` 装配进结构体；`:94 read_runtime_shape` 是三档 warn 的唯一落点——
  **旁路若要加强校验，请改这里，别在 runtime.rs 重复一套判定**。
- `:66 empty_llm_fields()`：`llm_id` 为空 → `("", "", "", Null, LlmProtocol::default())`，即 CLI agent 无端点。

**`CliAgentConfig` 字段形状（`src-tauri/src/agent/cli/mod.rs:37`）**

`entry_id: String` / `display_name: String` / `command: String` / `args: Vec<String>` /
`env: serde_json::Map<String, Value>` / `cwd: Option<String>` / `resolved_command: Option<String>` /
`session_defaults: CliSessionDefaults{model,mode}` / `login_cmd: String` / `status_cmd: String` /
`last_handshake: Option<CliLastHandshake>{protocol_version: Option<i64>, auth_methods: Vec<String>,
agent_capabilities: Value, ok_at: Option<String>}`。serde 属性 `rename_all = "camelCase"` + 结构级 `default`。

**接旁路时会用到的现值**

- 旁路插入点：`runtime.rs` 的 `AgentTaskHandle::run_task`（签名 `cfg: AgentRuntimeConfig` 在 `:293`），
  `classify_intent` 调用在 `:432`，`:428` 是 `context::load_session_background`；
  `:482` 处有 `let mut cfg = cfg;`（旁路要放在哪一侧请自己判一次，别照抄本行号推断）。
- `cli_config.env` 要转成 `cli::process` 的 `ProcessSpec.env: Vec<(String,String)>`（`cli/process.rs:160`）——本棒故意不预转。
- `cli::acp::AcpRouter` 的 `decide_*` 系列是 D1 闸门唯一入口，B18-B 必须经过它
  （terminal/create 每次必问、批准只覆盖本次、不写 `host_grant`）。
- `CliAgentConfig` 没有 `config_options` 字段（§3.3 未列）。B19 若要缓存 configOptions，
  请**同时**改本类型与 §3.3，别只写库不写类型。

## 6. 本棒造成的持久副作用与撤销

| 落点 | 内容 | 撤销 |
|---|---|---|
| `C:\Users\Administrator\AppData\Local\Temp\wd-v54-probe\` | `copy.db`（已跑过 v54 ALTER 的副本，17 行 agent_info）、`copy.db-wal/-shm`、`probe_v54.mjs` | 整目录删除即可；**主会话做真库迁移前，这份副本不能当备份用**（它已经带 v54 列） |
| `%APPDATA%\com.workduo.dev\workduo.db` | **未改动**（mtime 仍 12-07 19:11；用 `{readOnly:true}` 复验） | 无需 |
| git | 两笔本地提交（`8b59c62`、`bcb72ad`），未 push | 主会话按单号表决定推送 |
| `src-tauri/target` | 一次 `cargo test --lib` + 三次 `cargo check/test` 增量 | 无需（未新建 test target，未动 Cargo.toml） |

顺带发现（不是本棒产物、未处理）：`%APPDATA%\com.workduo.dev\` 里有个
`UsersAdministratorAppDataLocalTempwdprobeworkduo.db`（0 字节，12-07 22:55）——
像是上一棒 `%TEMP%` 变量没展开留下的空文件。0 字节所以无数据风险，删不删由主会话定。

## 7. 编译期确认（硬约束复核）

改 Rust 前后各查一次 `netstat -ano | grep -E "18755|9223"` ⇒ **两次均为空**，
全程没有"实例在听时编 Rust"。本棒不需要起实例。
