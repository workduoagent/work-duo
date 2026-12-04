//! 工具契约与注册表（对应方案步骤 1）。
//!
//! `AgentTool`：所有工具（原生 / Skill / MCP）统一实现的 trait；调度器只认它。
//! `PermissionLevel`：敏感度分级，决定是否需要用户审批（ApprovalManager 据此挂起）。
//! `ToolRegistry`：name → Arc<dyn AgentTool> 的注册表；运行时向 LLM 暴露其 `get_tools_for_llm()`。
//! `PathGuard`：绝对沙箱守卫，归一化路径、拦截 `..` 越界与符号链接逃逸，约束工具只能
//!   在用户授权的工作空间（workspace）内活动。

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;

/// 工具执行敏感度分级。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionLevel {
    /// 只读安全（如读取文件、列出目录）：自动执行，无需审批。
    ReadSafe,
    /// 需用户审批（如修改文件、执行命令、沙箱运行）：触发 ApprovalManager 挂起。
    RequireApproval,
}

/// 工具副作用档位（AgentStudio 升级 M1 · 支柱四）。
///
/// 判据只有一条：**副作用越没越出工作区**。立项时定的四档是
/// 「只读 / 工作区内写 / 越界写 / 破坏性」，落地时发现"破坏性"和"外部系统写"是两个轴，
/// 混在一档会让判据重新变成"看名字猜"，故拆成：
///
/// | 档 | 含义 | 例 |
/// |---|---|---|
/// | Read | 无副作用 | read_file / grep_files / kb_search |
/// | WorkspaceWrite | 副作用可被 PathGuard **静态证明**限制在工作区内，或写平台自有存储 | write_file / edit_file / anchor_memory |
/// | OutsideWrite | 本机内但边界不可静态证明：命令与脚本执行、删除、移动、解包 | execute_command / delete_path / move_path |
/// | External | 离开本机：出网、远程服务器、调用第三方服务 | http_request / host__exec / generate_image |
///
/// "破坏性"不再单列档位，而是**参数级升档**（M1-3）：删工作区内文件 = WorkspaceWrite，
/// 删 `.git/` 或系统路径 = 按参数升为需确认。档位看能力，参数看现场。
///
/// `Unknown` 只给**编译期无法声明**的来源（MCP 远程工具由服务器动态提供）。
/// 判定按最严档处理并计入"待声明"清单——比"默认放行"安全，也比"拒绝注册"可行
/// （拒绝会让任何标准 MCP 服务器直接不可用，那不是收紧边界，是关掉生态）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolEffect {
    Read,
    WorkspaceWrite,
    OutsideWrite,
    External,
    Unknown,
}

impl ToolEffect {
    /// 档位名（策略日志、恢复面板工具栈、外部驱动可读）。
    pub fn as_str(self) -> &'static str {
        match self {
            ToolEffect::Read => "read",
            ToolEffect::WorkspaceWrite => "workspace_write",
            ToolEffect::OutsideWrite => "outside_write",
            ToolEffect::External => "external",
            ToolEffect::Unknown => "unknown",
        }
    }

    /// 当前（M1-1）审批闸的等价映射：只保留"要不要挂起"这一个维度。
    ///
    /// **这一步刻意不改变任何行为**——档位只是新落的声明面，判定仍在 `check_permission`。
    /// 等 M1-2 的四档模式接上，判定改为按"模式 × 档位"矩阵，`check_permission` 与
    /// `PermissionLevel` 一起删除。`Unknown` 按最严处理。
    pub fn to_permission_level(self) -> PermissionLevel {
        match self {
            ToolEffect::Read | ToolEffect::WorkspaceWrite => PermissionLevel::ReadSafe,
            ToolEffect::OutsideWrite | ToolEffect::External | ToolEffect::Unknown => {
                PermissionLevel::RequireApproval
            }
        }
    }
}

/// 工具执行上下文（运行时在每次调用时注入）。
#[derive(Debug, Clone, Default)]
pub struct ToolContext {
    /// 用户授权的工作空间根目录（PathGuard 以此为沙箱边界）。
    pub workspace: Option<PathBuf>,
    /// 是否允许该智能体使用沙箱环境（agent.allow_sandbox）。
    pub sandbox_enabled: bool,
    /// 当前智能体 ID（原生工具据此把产出归属到具体智能体，如记忆沉淀）。
    pub agent_id: String,
    /// 当前会话 ID（原生工具据此把跨会话记忆归属到会话；空闲/非运行态为 None）。
    pub session_id: Option<String>,
    /// 本次运行的**真** run id（`events::current_run_id()`，与 `agent_run` 台账同源；
    /// 服务器托管审计 `server_exec_log` 据此关联）。无 run 场景为 None。
    ///
    /// 🔴 T5-c 修 P3「一名两义」的落点：此字段此前被单 Agent 路径赋成 `cfg.round_id`
    /// （轮次 id），而小分队路径赋的是真 run id —— 同一个名字装两种 id，
    /// 后果不只是读错，而是 host 授权键在无 roundId 的 MCP 运行里退化成空串，
    /// 任何一次运行的授权都会被下一次运行认出"本任务内已记住"（见
    /// `host::authz::lookup_grant` 的空键闸与 `grant_run_key_is_never_blank` 单测）。
    /// 现在两条路径一律传真 run id，名字与值重新一致。
    pub run_id: Option<String>,
    /// HTTP 请求主机白名单（由 app_config.http_allowed_hosts 解析后透传）：空 = 不限制；
    /// 非空 = native__http_request 仅放行命中列表中的主机（含其子域）。
    pub http_allowed_hosts: Vec<String>,
    /// 本子任务运行类工具（`native__run_python_sandbox` / `native__run_node_sandbox`）的
    /// 执行结果（含退出码），供 verifier 的 `command_succeeded` 通用判定。仅运行工具写入，
    /// 串行执行下安全累积；流水线每轮结束后统一 drain 进 `session_tool_outputs`。
    pub run_outcomes: std::sync::Arc<std::sync::Mutex<Vec<RunOutcome>>>,
    /// 当前工具调用的 call_id（台账 D5：host__exec 流式输出事件据此关联前端工具步骤卡片；
    /// 非 LLM 工具轮场景为 None）。
    pub call_id: Option<String>,
    /// 本步终态提交槽（M1-A「终态由工具提交」）：`native__submit_step_result` 写入，
    /// `pipeline::run_subtask` 读取并据此收口。
    ///
    /// **每个子任务必须持有自己的槽**：同批步骤是 `join_all` 并行的（pipeline.rs:335），
    /// 共用一个 `ToolContext` 时 A 步的提交会被判给 B 步。`run_subtask` 进入时 clone
    /// ctx 并把本字段换成全新 Arc。
    pub step_submit: std::sync::Arc<std::sync::Mutex<Option<StepSubmission>>>,
    /// 本步骤是否为只读勘查步（B01·F-T6-04）：`run_subtask` 按 `PlanSubTask::read_only`
    /// 置入，`native__submit_step_result` 据此拒绝 `state=done` 收口。
    pub step_read_only: bool,
    /// 本步骤内已全文读取过的文件路径（B01·F-T6-03/11）：`read_file` 命中时返回短标记
    /// 而非重复全文，`run_subtask` 进入时把本字段换成全新集合（与 `step_submit` 同构）。
    pub step_reads: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<PathBuf>>>,
    /// 一次运行一份的文件内容缓存（B01·F-T6-11）：跨步骤复用读过的文件内容，
    /// 写类工具命中同一路径即失效。`run_pipeline` 创建并注入；简单聊天/小分队等
    /// 非 pipeline 路径保持 None，行为不变。
    pub read_cache: Option<std::sync::Arc<crate::agent::engine::native::ReadCache>>,
    /// 一次运行一份的「用户已拒绝」集合（B03·F-T6-08）：键 = `(tool_name, target)`。
    /// 同 run 同目标第二次命中审批 → 不弹卡，直接回"用户已拒绝"给模型；
    /// 连续第二次短路后触发该步骤进恢复面板（由 tool_round 统计）。
    /// `run_pipeline` 创建并注入（run 级生命周期 = 用户拒绝只在这次任务里有效，
    /// 下次任务重新问——不是"记住授权"那套被撤销机制的回来）。
    pub refused_targets: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<(String, String)>>>,
}

/// 步骤终态的取值（`submit_step_result` 的 `state` 参数，也是流水线唯一认的终态来源）。
///
/// 刻意不含 `skipped`：跳过是**用户/引擎的动作**，不是模型能提交的自评结论——
/// 模型自己宣布"这步不用做"正是 M1 要堵的洞（真机实测：只读规划档跳步仍记 succeeded）。
pub mod step_state {
    pub const DONE: &str = "done";
    pub const BLOCKED: &str = "blocked";
    pub const FAILED: &str = "failed";
    /// 只读勘查步专用收口（B01·F-T6-04/11）：勘查不产生交付物，禁止 `done`。
    pub const RECON: &str = "recon";
    pub const ALL: &[&str] = &[DONE, BLOCKED, FAILED, RECON];
}

/// 一次步骤终态提交（`SubTaskOutput` 的终态来源，M1-A）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepSubmission {
    /// `step_state` 之一。
    pub state: String,
    /// 本步交付了什么（进最终回复、台账摘要、产物登记）。
    pub summary: String,
    /// 凭什么说做完了（文件路径 / 命令退出码 / 测试结果）。空 = 无证据。
    pub evidence: String,
}

/// 工具执行错误。
#[derive(Debug)]
pub enum ToolError {
    /// 入参非法（如路径越界、缺必填字段）。
    InvalidArgs(String),
    /// 执行失败（含底层 IO / 进程错误）。
    ExecutionFailed(String),
    /// 权限不足（如未授权沙箱却请求 run_sandbox）。
    PermissionDenied(String),
}

/// 一次「运行类」工具执行的结构化结果（退出码为通用判定真相源）。
///
/// 替代原先只回 stdout 裸字符串的做法：进程退出码 0 = 运行成功，与语言 / 框架 /
/// 输出措辞 / emoji 完全无关（同 `cargo check` 退出 0 即通过的契约）。verifier 的
/// `command_succeeded` 直接读 `exit_code`，不再去 stdout 文本里猜「过了没」。
/// 失败信息（含 stderr）由 `run_script_with_selfheal` 以 `Err(String)` 返回，故此处只留成功路径字段。
#[derive(Debug, Clone, Default)]
pub struct ScriptRunResult {
    pub stdout: String,
    pub exit_code: Option<i32>,
}

/// 单个工具（运行类）在本子任务内的执行结果摘要，供 verifier 通用判定使用。
/// - `output`：工具 stdout（供 `stdout_contains` 精确子串匹配）；
/// - `exit_code`：进程退出码（`Some(0)` = 成功），供 `command_succeeded` 判定；
///   非运行类工具不写入此列表，故其 `exit_code` 恒为 `None`。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RunOutcome {
    pub output: String,
    pub exit_code: Option<i32>,
}

/// 授权域（HostAuthz 独立授权域分流，设计稿 docs/server-hosting-design.md §7.9）。
/// 调度器按域分流：Local → ApprovalManager（policy.rs 信号/grants）；
/// Host → HostAuthz（host_policy 信号 / host_grant 分表）。类型级杜绝串域。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthzDomain {
    Local,
    Host,
}

/// 工具行为元数据（台账 S6 进阶 / D1 第一步：**声明式**取代 runtime 侧按叶子名
/// 散落匹配的 `tool_op` / `is_file_mutating` / `is_file_reading` 三函数）。
///
/// 旧方案的坑：新增工具要记得去 runtime.rs 三个函数（+policy 映射）各补叶子名，
/// 漏配静默生效——文件变更工具漏标 = 不做快照 diff、不进 changed_files；
/// 危险工具漏标 op = policy 危险信号评估整段跳过。声明式后元数据与工具实现
/// 同处一地（写工具时自然看到），漏配面收敛为「写 impl 时漏一行」。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct ToolBehavior {
    /// 操作动词：前端工具行展示 + policy `EdgeOp::from_op_str` 危险信号评估入口。
    /// **会产生策略边的工具（write/edit/replace/delete/move/exec/http）必须声明**，
    /// 否则危险信号检测对该工具失效（静态 check_permission 主闸仍在，但边审批
    /// 策略/grants 失效）。None = 无专属性动词（通用展示、策略跳过）。
    pub op: Option<&'static str>,
    /// 文件变更类：执行前后快照 diff + `changed_files` 聚合（接管面板「已改文件」）。
    pub file_mutating: bool,
    /// 文件读取类：执行成功后登记知识图 `Read` 边（记录哪步读了哪些文件）。
    pub file_reading: bool,
}

/// 统一工具契约。
#[async_trait]
pub trait AgentTool: Send + Sync {
    /// 工具名（含命名空间，如 `native__edit_file`、`mcp__mineru__parse`）。
    fn name(&self) -> String;

    /// 对外暴露给 LLM 的 OpenAI function-calling 定义（name / description / parameters）。
    fn tool_definition(&self) -> serde_json::Value;

    /// 敏感度分级（决定是否需要审批）。
    fn check_permission(&self, _args: &serde_json::Value) -> PermissionLevel;

    /// 副作用档位（M1 判据主输入）。**无默认实现**：新增工具不声明就编译不过，
    /// 这是"编译器逼着补"的落点——旧的 5 份关键词词表之所以越长越多，
    /// 就是因为漏声明的代价是静默放行而不是编译错误。
    fn effect(&self) -> ToolEffect;

    /// 授权域（默认 Local=本地审批边界；`host__*` 工具返回 Host 走 HostAuthz）。
    fn authz_domain(&self) -> AuthzDomain {
        AuthzDomain::Local
    }

    /// 行为元数据（声明式，默认「无动词 / 非变更 / 非读取」）。
    /// 语义见 [`ToolBehavior`]；危险操作类工具必须覆写 op 字段。
    fn behavior(&self) -> ToolBehavior {
        ToolBehavior::default()
    }

    /// 执行工具（args 为 LLM 传入的 JSON 参数）。
    async fn execute(&self, args: serde_json::Value, ctx: &ToolContext)
        -> Result<String, ToolError>;
}

/// 副作用档位对账行（`ToolRegistry::effect_audit()` 产出）。
///
/// `declared != current` 就是 M1-2 换判据时**行为会变**的工具。做成代码而不是笔记：
/// 旧的 5 份关键词词表正是靠"人记住还有哪些没迁"长出来的。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectAuditRow {
    pub tool: String,
    pub effect: ToolEffect,
    /// 按声明档位应有的闸。
    pub declared: PermissionLevel,
    /// 现行 `check_permission` 给的闸。
    pub current: PermissionLevel,
}

impl EffectAuditRow {
    pub fn diverges(&self) -> bool {
        self.declared != self.current
    }
}

/// 工具注册表：name → 工具实例。
#[derive(Clone, Default)]
pub struct ToolRegistry {
    tools: HashMap<String, Arc<dyn AgentTool>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self {
            tools: HashMap::new(),
        }
    }

    /// 注册一个工具（重名将被覆盖）。
    pub fn register(&mut self, tool: Arc<dyn AgentTool>) {
        self.tools.insert(tool.name(), tool);
    }

    /// 按 name 取工具（供调度器派发）。
    pub fn get(&self, name: &str) -> Option<Arc<dyn AgentTool>> {
        self.tools.get(name).cloned()
    }

    /// 列出已注册工具名（接管面板展示原生工具栈用，2b-2）。
    pub fn tool_names(&self) -> Vec<String> {
        self.tools.keys().cloned().collect()
    }

    /// 副作用档位对账行：声明的档位、按档位应有的闸、当前实际的闸。
    pub fn effect_audit(&self) -> Vec<EffectAuditRow> {
        let empty = serde_json::Value::Null;
        let mut rows: Vec<EffectAuditRow> = self
            .tools
            .values()
            .map(|t| EffectAuditRow {
                tool: t.name(),
                effect: t.effect(),
                declared: t.effect().to_permission_level(),
                current: t.check_permission(&empty),
            })
            .collect();
        rows.sort_by(|a, b| a.tool.cmp(&b.tool));
        rows
    }

    /// S2（§4.2）角色工具面：按谓词裁剪注册表（allowlist/denylist 的能力层落点）。
    /// 裁剪必须发生在成员规划之前——planner_digest 从本表派生（S6），大纲与能力自动同源。
    pub fn retain(&mut self, keep: impl Fn(&str) -> bool) {
        self.tools.retain(|name, _| keep(name));
    }

    /// 生成给 LLM 的 tools 数组（OpenAI function-calling 格式）。
    ///
    /// **必须按工具名排序**（T4-a）。`self.tools` 是 HashMap，迭代顺序不保证稳定，
    /// 而这个数组是整段请求里最长的一份"每次调用都重发"的前缀——顺序一变，
    /// 网关侧任何按前缀命中的缓存都从这里断掉，而且**同一份注册表在两次运行间
    /// 可能给出不同顺序**，连"同角色同题两轮首调用逐字节相同"这条判据都立不住。
    /// 同文件的 `planner_digest`（下方）与 `simple_chat.rs` 的工具收集本来就排了序，
    /// 之前只有主执行路径漏了这一步。
    ///
    /// ⚠️ 排序会改变 tools 数组顺序，而顺序对模型是提示的一部分 ⇒ 属可观察行为变化，
    /// 验收要真机对比一轮，不能只看单测绿。
    pub fn get_tools_for_llm(&self) -> Vec<serde_json::Value> {
        // 注册表的键就是 `tool.name()`（见 `register`），按它排即按工具名排。
        let mut named: Vec<(&String, serde_json::Value)> = self
            .tools
            .iter()
            .map(|(name, t)| (name, t.tool_definition()))
            .collect();
        named.sort_by(|a, b| a.0.cmp(b.0));
        named.into_iter().map(|(_, def)| def).collect()
    }

    /// 规划器能力摘要（台账 S6：工具「提示与能力同源」自动化）。
    ///
    /// 从全部已注册工具的 `tool_definition()` 自动派生 `(工具名, 一句话摘要)` 清单，
    /// `planner::capability_outline` 的工具清单以此为准——**未注册的工具不会出现在
    /// 大纲，新增/删除工具无需改 planner**，消灭「注册表与能力大纲双维护」
    /// （漏写=规划器判任务不可执行，2026-09-25 E2E 实锤）。
    /// 按工具名排序保证输出稳定（HashMap 遍历序随机，大纲文案需确定性）。
    pub fn planner_digest(&self) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = self
            .tools
            .values()
            .map(|t| {
                let def = t.tool_definition();
                let desc = def
                    .get("function")
                    .and_then(|f| f.get("description"))
                    .and_then(|d| d.as_str())
                    .unwrap_or("");
                (t.name(), first_sentence(desc))
            })
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }
}

/// 取工具描述首句作规划摘要（台账 S6）：按 `。`/`；`/`;`/换行 切第一段，
/// 超长截断到 48 字符（规划大纲只需「这是干什么的」，细则由执行模型的 tools
/// 数组全量 description 承载）。
fn first_sentence(desc: &str) -> String {
    let head = desc
        .split(['。', '；', ';', '\n', '\r'])
        .map(str::trim)
        .find(|s| !s.is_empty())
        .unwrap_or("");
    head.chars().take(48).collect()
}

#[cfg(test)]
mod digest_tests {
    use super::first_sentence;

    #[test]
    fn first_sentence_takes_first_clause() {
        assert_eq!(
            first_sentence("读取工作空间内指定路径的文件。支持文本与图片。第二句"),
            "读取工作空间内指定路径的文件"
        );
    }

    #[test]
    fn first_sentence_splits_on_semicolon_and_newline() {
        assert_eq!(first_sentence("执行命令；第二个分句\n第二行"), "执行命令");
        assert_eq!(first_sentence("a; b; c"), "a");
    }

    #[test]
    fn first_sentence_truncates_long_head() {
        let long = "这是一个没有任何句读的超长描述".repeat(10);
        let out = first_sentence(&long);
        assert_eq!(out.chars().count(), 48);
    }

    #[test]
    fn first_sentence_handles_empty_and_whitespace() {
        assert_eq!(first_sentence(""), "");
        assert_eq!(first_sentence("   \n  x。y"), "x");
    }
}

/// 绝对沙箱守卫。
///
/// 所有涉及文件系统的原生工具都必须先经 `PathGuard::check` 归一化并校验，
/// 确保解析后的最终路径仍在 `ctx.workspace` 内，防止 `../` 越界或符号链接逃逸。
pub struct PathGuard;

impl PathGuard {
    /// 校验并归一化相对/绝对路径，返回绝对路径。
    ///
    /// - `workspace` 为 None 时拒绝一切文件操作（未授权工作空间）；
    /// - 解析后路径必须仍位于 workspace 之下（含 workspace 自身），否则返回 InvalidArgs。
    pub fn check(path: &str, ctx: &ToolContext) -> Result<PathBuf, ToolError> {
        let ws = ctx
            .workspace
            .as_ref()
            .ok_or_else(|| ToolError::PermissionDenied("未设置工作空间，文件操作被拒绝".into()))?;

        let candidate = if Path::new(path).is_absolute() {
            PathBuf::from(path)
        } else {
            ws.join(path)
        };

        // 两级归一化：
        // ① 文件存在 → canonicalize 拿到真实物理路径（解析 symlink），边界比对最准；
        // ② 文件不存在（如「要新建的文件」）→ canonicalize 失败，回退纯组件级的逻辑归一化，
        //    解析 `..`/`.` 后做边界比对。注意：不能把 canonicalize 失败的原样路径直接比，
        //    否则 `../../etc/passwd` 这类含 `..` 的路径会被 starts_with 按组件前缀误判「在工作空间内」（越界漏洞）。
        let normalized = match std::fs::canonicalize(&candidate) {
            Ok(real) => real,
            Err(_) => logical_normalize(&candidate)?,
        };

        let ws_norm = match std::fs::canonicalize(ws) {
            Ok(real) => real,
            Err(_) => logical_normalize(ws)?,
        };

        // 比较前统一剥离 Windows 的 `\\?\` 前缀（verbatim 前缀）并（Windows 下）忽略大小写：
        // 文件存在时 canonicalize 返回带 `\\?\` 前缀的绝对路径，不存在时回退到不带前缀的原样
        // 路径，二者混用会导致 starts_with 误判「越界」（同在工作空间内却报失败）。
        let n = normalize_for_guard(&normalized);
        let w = normalize_for_guard(&ws_norm);
        if n != w && !n.starts_with(&w) {
            return Err(ToolError::InvalidArgs(format!(
                "路径越界：{} 不在工作空间 {} 之内",
                normalized.display(),
                ws_norm.display()
            )));
        }
        Ok(normalized)
    }

    /// TOCTOU 二次确认：文件句柄已打开后，确认其真实物理路径未逃逸出 workspace。
    ///
    /// - Unix：基于文件描述符解析 `/proc/self/fd/<fd>` 的真实路径（强保证，可捕获 symlink 替换）；
    /// - Windows：无 `/proc/self/fd`，退化为对 abs 重新 canonicalize 并与 workspace 比对
    ///   （仍优于单次 `check` 校验，能捕获 open 前的 symlink 替换窗口）。
    pub fn verify_opened(
        abs: &Path,
        file: &std::fs::File,
        ctx: &ToolContext,
    ) -> Result<(), ToolError> {
        let ws = ctx
            .workspace
            .as_ref()
            .ok_or_else(|| ToolError::PermissionDenied("未设置工作空间，文件操作被拒绝".into()))?;
        let real = resolve_real_path(abs, file)?;
        let ws_norm = std::fs::canonicalize(ws).unwrap_or_else(|_| ws.clone());
        let r = normalize_for_guard(&real);
        let w = normalize_for_guard(&ws_norm);
        if r != w && !r.starts_with(&w) {
            return Err(ToolError::PermissionDenied(format!(
                "TOCTOU 检测：文件真实路径 {:?} 逃逸工作空间 {:?}",
                real, ws_norm
            )));
        }
        Ok(())
    }
}

/// 解析已打开文件句柄的真实物理路径（平台相关），供 `verify_opened` 做边界比对。
#[cfg(unix)]
fn resolve_real_path(abs: &Path, file: &std::fs::File) -> Result<PathBuf, ToolError> {
    let _ = abs;
    use std::os::unix::io::AsRawFd;
    let fd = file.as_raw_fd();
    std::fs::canonicalize(format!("/proc/self/fd/{}", fd))
        .map_err(|e| ToolError::PermissionDenied(format!("TOCTOU：无法解析 fd 真实路径：{e}")))
}

#[cfg(windows)]
fn resolve_real_path(abs: &Path, _file: &std::fs::File) -> Result<PathBuf, ToolError> {
    let _ = abs;
    std::fs::canonicalize(abs)
        .map_err(|e| ToolError::PermissionDenied(format!("TOCTOU：无法确认文件真实路径：{e}")))
}

#[cfg(not(any(unix, windows)))]
fn resolve_real_path(abs: &Path, _file: &std::fs::File) -> Result<PathBuf, ToolError> {
    let _ = abs;
    Err(ToolError::PermissionDenied(
        "当前平台不支持文件描述符级 TOCTOU 校验".into(),
    ))
}

/// 路径比较前的归一化：剥离 Windows 的 `\\?\` 前缀（verbatim 前缀），Windows 下转小写，
/// 使「文件存在（带前缀）」与「文件不存在（无前缀）」两种情形下的路径可一致比较。
fn normalize_for_guard(p: &Path) -> PathBuf {
    let s = p.to_string_lossy().replace("\\\\?\\", "");
    let s = if cfg!(windows) { s.to_lowercase() } else { s };
    PathBuf::from(s)
}

/// 纯逻辑路径归一化（不依赖文件是否存在，不做任何 IO）。
///
/// 逐个组件处理：遇 `..` 弹出上一段；遇 `.` 跳过；其余压栈。用于 `canonicalize`
/// 失败（目标不存在）时的边界比对——把 `a/../b.txt` 解析为 `ws/b.txt`、把
/// `../../etc/passwd` 解析为 `etc/passwd`（明显越界）。
///
/// **逃逸判定**：若 `..` 弹出导致栈空（已到文件系统根仍上溯，或相对路径回退越过起点），
/// 视为路径逃逸工作空间边界，返回 `InvalidArgs` 拒绝，而非「尽力而为」继续比对。
fn logical_normalize(p: &Path) -> Result<PathBuf, ToolError> {
    let mut stack: Vec<Component> = Vec::new();
    for comp in p.components() {
        match comp {
            Component::ParentDir => {
                // 弹出上一段；若已到根或相对起点（栈空）则视为逃逸。
                match stack.last() {
                    None => {
                        return Err(ToolError::InvalidArgs(format!(
                            "路径逃逸工作空间边界：{}",
                            p.display()
                        )))
                    }
                    Some(c) if matches!(c, Component::RootDir | Component::Prefix(_)) => {
                        return Err(ToolError::InvalidArgs(format!(
                            "路径逃逸工作空间边界：{}",
                            p.display()
                        )))
                    }
                    Some(_) => {
                        stack.pop();
                    }
                }
            }
            Component::CurDir => { /* 跳过 `.` */ }
            other => stack.push(other),
        }
    }
    let mut result = PathBuf::new();
    for comp in stack {
        result.push(comp.as_os_str());
    }
    Ok(result)
}


#[cfg(test)]
mod path_guard_tests {
    use super::*;
    use std::path::Path;

    /// F028 复核：**走查报告称「`C:foo` 盘符相对路径可逃逸」，实测为误判。**
    ///
    /// Rust 的 `Path::new("C:foo.txt").is_absolute()` 为 false（走`ws.join` 分支），
    /// 但 `Path::join` 在右侧含 Prefix 组件时会**丢弃左侧前缀**（Windows 语义），
    /// 于是 candidate 仍是 `C:foo.txt` 而非 `D:/workspace/C:foo.txt`；
    /// `logical_normalize` 保留 Prefix 段，最终 `starts_with(ws)` 为 false →
    /// **被正确拒绝**。
    ///
    /// 本测试把该结论固化为回归断言——若将来 `PathGuard::check` 的
    /// is_absolute/join 语义或归一化逻辑变更导致真实逃逸，此测试会立即失败。
    #[test]
    fn drive_relative_prefix_is_rejected_not_escaped() {
        // 关键前提：Rust Path::join 对含盘符前缀的右侧 operand 会替换整个路径
        let ws = Path::new(r"D:/workspace");
        let candidate = ws.join(Path::new(r"C:foo.txt"));
        assert_eq!(
            candidate, Path::new(r"C:foo.txt"),
            "Rust Path::join 遇盘符前缀应丢弃左侧，而非拼成 workspace\\C:foo.txt"
        );
        // 且归一化后不以 workspace 开头
        let normalized = logical_normalize(&candidate).expect("含 Prefix 但无 ..，不应判逃逸");
        assert!(
            !normalized.starts_with(ws),
            "盘符相对路径归一化后必须落在 workspace 之外（被拒绝），实际={normalized:?}"
        );
    }

    #[test]
    fn parent_dir_escape_is_rejected() {
        let ws = Path::new(r"D:/workspace");
        let candidate = ws.join(Path::new(r"..\..\Windows\evil.txt"));
        // logical_normalize 在栈顶为 Root/Prefix 时报逃逸
        assert!(
            logical_normalize(&candidate).is_err(),
            "连续 .. 越过盘符根必须被判逃逸"
        );
    }

    #[test]
    fn plain_relative_stays_inside_workspace() {
        let ws = Path::new(r"D:/workspace");
        let candidate = ws.join(Path::new(r"sub\file.txt"));
        let normalized = logical_normalize(&candidate).expect("合法相对路径不应判逃逸");
        assert!(normalized.starts_with(ws));
    }

    #[test]
    fn boundary_prefix_sibling_not_mistaken_as_inside() {
        // 字符串前缀比对的经典陷阱：base=D:/proj 时 D:/proj_secret 不应被放行
        let base = Path::new(r"D:/proj");
        let sibling = Path::new(r"D:/proj_secret/x.txt");
        assert!(
            !sibling.starts_with(base),
            "组件级比对不应把兄弟目录误判为在 base 之内"
        );
    }
}

#[cfg(test)]
mod registry_order_tests {
    use super::*;
    use std::sync::Arc;

    /// 只为钉住「tools 数组按工具名排序」这条不变量的假工具。
    ///
    /// 排序是 T4-a 的前置条件：`self.tools` 是 HashMap，迭代顺序不保证稳定，
    /// 而这个数组是每次 LLM 调用都要重发的最长一段前缀——顺序一抖，
    /// 网关侧按前缀命中的缓存就断在这里，连"同角色同题两轮首调用逐字节相同"都立不住。
    struct StubTool(&'static str);

    #[async_trait]
    impl AgentTool for StubTool {
        fn name(&self) -> String {
            self.0.to_string()
        }
        fn tool_definition(&self) -> serde_json::Value {
            serde_json::json!({ "type": "function", "function": { "name": self.0 } })
        }
        fn check_permission(&self, _args: &serde_json::Value) -> PermissionLevel {
            PermissionLevel::ReadSafe
        }
        fn effect(&self) -> ToolEffect {
            ToolEffect::Read
        }
        async fn execute(
            &self,
            _args: serde_json::Value,
            _ctx: &ToolContext,
        ) -> Result<String, ToolError> {
            Ok(self.0.to_string())
        }
    }

    fn names(defs: &[serde_json::Value]) -> Vec<String> {
        defs.iter()
            .map(|d| d["function"]["name"].as_str().unwrap().to_string())
            .collect()
    }

    /// 注册顺序故意打乱；输出必须按名字升序，且重复调用逐字节一致。
    #[test]
    fn tools_array_is_sorted_by_name_so_the_prefix_is_reproducible() {
        let mut reg = ToolRegistry::new();
        for n in [
            "native__write_file",
            "native__edit_file",
            "custom__zeta",
            "native__read_file",
            "alpha_tool",
        ] {
            reg.register(Arc::new(StubTool(n)));
        }
        let got = names(&reg.get_tools_for_llm());
        assert_eq!(
            got,
            vec![
                "alpha_tool",
                "custom__zeta",
                "native__edit_file",
                "native__read_file",
                "native__write_file"
            ],
            "tools 数组没按名字排序 ⇒ 前缀会在不同运行间抖动"
        );
        assert_eq!(got, names(&reg.get_tools_for_llm()), "同一注册表两次取出的顺序不一致");
    }
}
