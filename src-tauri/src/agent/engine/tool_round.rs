//! 复合任务工具轮执行（S1 拆分自 runtime.rs，台账 §2.1）。
//!
//! run_tool_calls_round：模型返回 tool_calls 后的执行回路（审批分流 / host 域门禁 /
//! 结果回灌 / 连续错误熔断 / ToolRoundStats 统计）。pipeline.rs 经 runtime re-export 调用。

use tokio::time::timeout;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tauri::AppHandle;

use crate::agent::events;
use crate::agent::engine::llm::StreamOutcome;
use crate::agent::engine::tools::{ToolContext, ToolError, ToolRegistry};
use crate::agent::hitl::approval::{ApprovalManager, ApprovalOutcome};
use crate::agent::types::{ApprovalRequest, AgentRuntimeConfig, ToolStep};
use crate::agent::engine::protocol::{parse_tool_call, ParseOutcome};
use crate::agent::engine::runtime::{clip, now_ms};

/// 工具返回结果物理截断阈值（字符）。防止超大输出撑爆上下文、无谓消耗 Token。
const MAX_TOOL_OUTPUT_LENGTH: usize = 15000;

/// 审批 Skip 回灌给 LLM 的文案。成员上下文更强硬地阻止重试——2026-10-01 复盘：
/// 审批超时 Skip 后模型常原样重发同一工具，每次重试都是新 approvalId、新系统通知，
/// 形成「通知连发而界面无卡」的循环。
fn approval_skip_note(member: bool) -> &'static str {
    if member {
        "用户未授权该操作（已跳过）。不要再次请求同一工具；请改用其他方案或继续执行后续步骤"
    } else {
        "用户跳过执行（未授权），按原计划继续后续步骤"
    }
}

/// 等一张审批卡的决策：**广播 → 台账置「等待决策」→ 挂起 → 复原**（T5-a 修 P1 的落点之一）。
///
/// 三个挂起点（host 域 / 现场升档 / 敏感操作）过去各写一遍"广播 + timeout + 清理"，
/// 若 park 也写成三遍，漏掉任意一处就等于那一类卡对外不可见——而"没人答"与"在干活"
/// 长得一样正是 P1 的原始形态。收进这一条之后，新增第四类审批卡自动带上挂起可见性。
///
/// `needs_emit=false`（已被策略短路：无人值守低危自动批）时**既不广播也不置位**：
/// 那时根本没有卡在等人点头，把台账写成"等待决策"是朝反方向撒谎，
/// 且会渲染一张点掉还报「已失效」的死卡（2026-10-01 复盘 P4 同一因果）。
async fn await_approval(
    app: &AppHandle,
    approval: &ApprovalManager,
    req: &ApprovalRequest,
    suspended: crate::agent::hitl::approval::SuspendOutcome,
    label: &str,
) -> ApprovalOutcome {
    let approval_id = req.approval_id.clone();
    if !suspended.needs_emit {
        tracing::info!(
            "[agent] tool_round: {label} 审批被策略短路（无卡），不广播也不置挂起态 approval_id={approval_id}"
        );
        return match suspended.rx.await {
            Ok(o) => o,
            Err(_) => {
                approval.cancel(&approval_id).await;
                ApprovalOutcome::Cancelled("审批通道已撤销（策略短路后接收端失效）")
            }
        };
    }
    if let Some(sid) = approval.member_squad_id() {
        events::emit_member_awaiting_approval(app, req, sid);
    } else {
        events::emit_awaiting_approval(app, req);
    }
    let outcome: ApprovalOutcome = match crate::agent::run::awaiting_decision(
        app,
        crate::agent::run::AwaitingInfo::new("tool", format!("{label}：{}", req.tool_name)),
        timeout(Duration::from_secs(approval.approval_timeout_secs()), suspended.rx),
    )
    .await
    {
        Ok(Ok(o)) => o,
        // 通道断（发送端被 drop）与超时是两件事，M1-B 起各归各的变体：
        // 前者是任务被停止/窗口关闭（Cancelled），后者是没人答（Timeout）。
        Ok(Err(_)) => {
            approval.cancel(&approval_id).await;
            ApprovalOutcome::Cancelled("审批通道已撤销（任务停止或窗口关闭）")
        }
        Err(_) => {
            approval.cancel(&approval_id).await;
            ApprovalOutcome::Timeout("等待人工决策超时")
        }
    };
    tracing::info!(
        "[agent] tool_round: {label} 审批完成 approval_id={} outcome={:?}",
        approval_id,
        outcome,
    );
    outcome
}

/// 单轮工具执行结果统计（供连续错误熔断判定）。
pub(crate) struct ToolRoundStats {
    pub had_success: bool,
    pub had_error: bool,
    /// 本轮是否因「整任务被取消」而中止（M1-B）：审批通道被撤走（停止 / 成员 run 结束 / 窗口关闭）
    /// 时置位。`run_subtask` 据此直接按 `cancelled` 收口——不是"这一步失败/被跳过"，
    /// 因此不进降级名单、也不弹恢复卡。
    pub cancelled: bool,
    /// 本轮最后一个失败工具的错误文本（供恢复面板回显真实受阻原因）。
    pub last_error: Option<String>,
    /// 本轮最后一个失败工具的命令文本（沙箱 code / execute_command 的 command / 路径类字段），
    /// 供恢复面板回显现场。
    pub last_failed_command: Option<String>,
    /// 本轮是否有工具的目标命中受保护位置（`.env` / CI 配置 / lockfile / 系统目录）或越出
    /// 工作区根。这是恢复面板 A/B 分档的**事实来源**：取代过去扫失败文本关键词的做法。
    /// 与"这一步最后有没有真被执行"无关——升档命中过就算，动过的就是危险位置。
    pub risk_target: bool,
    /// 本轮文件变更类工具实际触碰过的路径（write/edit/delete/move 的 path 去重），
    /// 供 `run_subtask` 聚合为 `SubTaskOutput.changed_files`，驱动接管面板「已改文件」区（2b-2）。
    pub changed_files: std::collections::HashSet<String>,
    /// 本轮文件读取类工具实际读过的路径（read_file 的 path 去重），
    /// 供 `run_subtask` 聚合为 `SubTaskOutput.read_files`，阶段二图驱动写 `Read` 边（记录「哪步读了哪些文件」）。
    pub read_files: std::collections::HashSet<String>,
    /// 本轮是否「整轮只有缓存命中的 read_file」（B01·F-T6-03/11）：≥1 次工具调用、
    /// 全部是 read_file 且全部命中本步读集（返回短标记）、无错误、无其他工具。
    /// `run_subtask` 据此让该轮不计入工具轮预算（上限 MAX_FREE_READ_ROUNDS）。
    pub cache_hit_only: bool,
}

/// 工具「操作类型」与文件变更/读取判定已声明式化（台账 S6 进阶 / D1 第一步）：
/// 见 `tools::ToolBehavior` 与各工具 impl 的 `behavior()` 覆写；
/// 旧 `tool_op` / `is_file_mutating` / `is_file_reading` 叶子名匹配函数已删除。

/// 从工具入参提取「目标路径 / 对象」：优先 path，其次 file/source/url/command。
fn tool_path(args: &Value) -> Option<String> {
    for k in ["path", "file", "source", "from", "url", "command"] {
        if let Some(s) = args.get(k).and_then(|v| v.as_str()) {
            let s = s.trim();
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
    }
    None
}

/// B03·F-T6-08（拒绝短路）的判定核心（纯函数，供机检直测）：
/// `(tool_name, target)` 落在 run 级「用户已拒绝」集合 ⇒ 返回回灌给模型的拒绝文案；
/// 没拒绝过 ⇒ None（照常走审批）。target 与审批卡展示的"目标"同一来源（tool_path）。
fn refusal_short_circuit(
    refused: &std::sync::Mutex<std::collections::HashSet<(String, String)>>,
    tool_name: &str,
    args: &Value,
) -> Option<String> {
    let target = tool_path(args)?;
    if target.is_empty() {
        return None;
    }
    let hit = refused
        .lock()
        .map(|s| s.contains(&(tool_name.to_string(), target.clone())))
        .unwrap_or(false);
    if !hit {
        return None;
    }
    Some(format!(
        "用户已在本次任务中拒绝过对同一目标（{target}）的 {tool_name} 操作，不再重复询问；\
请不要再尝试改动该目标，直接基于既有结果继续或说明受阻原因。"
    ))
}

/// 从失败工具入参提取「命令文本」：沙箱 `code` > `command` > 路径类字段 > 整段 args（截断），
/// 供 `classify_tier` 风险词匹配（如 `package-lock.json` / `/etc/` 命中升档 B）。
/// 优先取真正会被执行的命令体（`code` / `command`），避免把整段 JSON 参数灌进风险匹配。
fn tool_command(args: &Value) -> Option<String> {
    for k in ["code", "command"] {
        if let Some(s) = args.get(k).and_then(|v| v.as_str()) {
            let s = s.trim();
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
    }
    if let Some(p) = tool_path(args) {
        return Some(p);
    }
    let full = serde_json::to_string(args).unwrap_or_default();
    // 字符安全截断（不能用字节下标：中文多字节字符切在边界内会 panic，
    // 实测 anchor_memory 的中文 args 触发 tokio worker panic → 任务静默卡死）。
    if full.chars().count() > 800 {
        Some(format!("{}…", full.chars().take(800).collect::<String>()))
    } else {
        Some(full)
    }
}

/// 「这个工具没被执行」的现场信息——Skip 与 Timeout 两条分支共用同一份记账。
struct UnexecutedTool<'a> {
    step_id: &'a str,
    tool_name: &'a str,
    call_id: &'a str,
    args: &'a Value,
    sensitive: bool,
    current_step: usize,
    op: Option<&'a str>,
    path_arg: &'a Option<String>,
}

/// 未获授权 / 未获人工决策的公共记账：工具行落 `failed`（否则前端那行永远转圈）、
/// 原因作为 tool 结果回灌模型（每个 tool_call 都必须有回执，否则下一轮请求直接报错）、
/// 运行打降级标记。`note` 是给用户看的文本，`degrade` 是台账里的降级原因。
fn record_unexecuted_tool(
    app: &AppHandle,
    t: &UnexecutedTool<'_>,
    messages: &mut Vec<Value>,
    degrade: String,
    note: &str,
) {
    // 空 degrade = 这次不该进降级名单（取消分支：终态是 cancelled，不是 completed_with_skips）。
    if !degrade.is_empty() {
        events::mark_run_degraded(degrade);
    }
    events::emit_tool_finished(app, &ToolStep {
        call_id: t.step_id.into(),
        tool_name: t.tool_name.into(),
        status: "failed".into(),
        sensitive: t.sensitive,
        args: Some(serde_json::to_string(t.args).unwrap_or_default()),
        result: Some(note.into()),
        duration_ms: None,
        created_at: now_ms(),
        step: Some(t.current_step),
        op: t.op.map(|s| s.to_string()),
        path: t.path_arg.clone(),
        lines_added: None,
        lines_removed: None,
    });
    messages.push(json!({
        "role": "tool",
        "tool_call_id": t.call_id,
        "content": note
    }));
}

/// 执行一轮 LLM 返回的全部 tool_calls：把 assistant 消息与所有工具结果按序压入 messages。
/// `run_task`（遗留全局循环）与 `pipeline`（微 ReAct 子任务）共用，避免两份逻辑漂移。
///
/// 固定环节：参数 JSON 自愈回灌（ParseError）→ 注册表查找 → 敏感工具审批挂起
/// → 执行 → `truncate_tool_output(15000)` 物理截断 → 推送 tool_started/finished 事件。
#[allow(clippy::too_many_arguments)]
#[tracing::instrument(skip_all)]
pub(crate) async fn run_tool_calls_round(
    app: &AppHandle,
    registry: &ToolRegistry,
    ctx: &ToolContext,
    approval: &ApprovalManager,
    cfg: &AgentRuntimeConfig,
    messages: &mut Vec<Value>,
    outcome: &StreamOutcome,
    // 当前子任务步骤序号：用于把工具调用精确归属到对应步骤卡片（前端按 step 展示工具调用列表）。
    current_step: usize,
) -> ToolRoundStats {
    messages.push(json!({
        "role": "assistant",
        "content": outcome.content,
        "tool_calls": outcome.tool_calls.clone()
    }));

    let mut iter_had_error = false;
    let mut iter_had_success = false;
    let mut round_cancelled = false;
    let mut last_err: Option<String> = None;
    let mut last_failed_command: Option<String> = None;
    let mut risk_target = false;
    // B03·F-T6-08：本轮"命中用户已拒绝集合"的短路次数（连续 2 次 ⇒ 终止本步骤）。
    let mut short_circuit_count = 0usize;
    let mut iter_changed_files: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut iter_read_files: std::collections::HashSet<String> = std::collections::HashSet::new();
    // B01·F-T6-03/11：本轮 read_file 调用数与其中命中本步读集（返回短标记）的次数。
    // 整轮只有缓存命中读 ⇒ `cache_hit_only`，该轮不计入工具轮预算（见 run_subtask）。
    let mut iter_read_calls: usize = 0;
    let mut iter_read_cache_hits: usize = 0;
    let mut iter_other_tools: usize = 0;
    // 接管补充指示（审批 Takeover 时捕获）。T5-b 第 5 步改的是**落点与次数**，不是文案来源：
    //  ① 落点：原来每条工具调用执行完就当场插一条 user 消息，位置落在
    //     `assistant(tool_calls)` 与它剩下的 tool 结果**之间**——而本文件上方注释自己就写着
    //     "assistant.tool_calls 后必须跟对应 tool 消息"。现统一挪到整轮 tool 结果齐了之后、
    //     下一次 LLM 调用之前，与 T5-b 插话信箱的安全点是同一个位置。
    //  ② 次数：同一轮里用户对多张卡填了同一段指示，原来会重复追加 N 条；现在按内容去重。
    // 施工图（附录 E.2 第 5 步）把成因写成"变量在多次工具调用间复用"，那条不成立：
    // `takeover_guidance` 原本就声明在循环体内。实况记在值守手册与方案落地实况里。
    let mut takeover_notes: Vec<String> = Vec::new();

    for tc in &outcome.tool_calls {
        let (call_id, tool_name, args) = match parse_tool_call(tc) {
            ParseOutcome::Ready { call_id, name, args } => (call_id, name, args),
            ParseOutcome::ParseError { call_id, name, error } => {
                // 幻觉自愈：把 JSON 解析错误作为 ToolResult 回传，强制模型下一轮纠错。
                tracing::error!(
                    "[agent] tool_round: 工具参数 JSON 解析失败 name={} err={}",
                    name,
                    clip(&error, 300),
                );
                iter_had_error = true;
                events::emit_error(app, &format!("工具参数 JSON 解析失败：{name}"));
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": call_id,
                    "content": format!("JSON parse error: {error}. Please strictly check your escape characters and output valid JSON arguments.")
                }));
                continue;
            }
            ParseOutcome::Skip => {
                tracing::warn!(
                    "[agent] tool_round: 工具调用字段缺失，跳过 raw_tool_call={}",
                    clip(&tc.to_string(), 500),
                );
                events::emit_error(app, "工具调用字段缺失，跳过");
                continue;
            }
        };

        let tool = match registry.get(&tool_name) {
            Some(t) => t,
            None => {
                tracing::error!("[agent] tool_round: 注册表找不到模型请求的工具 name={}", tool_name);
                events::emit_error(app, &format!("未知工具：{tool_name}"));
                continue;
            }
        };
        // 台账 S6 进阶：声明式行为元数据（op 动词 / 文件变更 / 文件读取），
        // 与工具实现同处一地，替代旧叶子名散落匹配。
        let beh = tool.behavior();

        tracing::info!(
            "[agent] tool_round: 执行工具 {} (call_id={}) 参数={}",
            tool_name,
            call_id,
            clip(&serde_json::to_string(&args).unwrap_or_default(), 800),
        );

        let step_id = call_id.clone();
        // T5-c（修 P3）：授权与审计的归属键取**真** run id（台账、插话审计同一个值），
        // 不再用 `cfg.round_id` 顶替。理由不是命名洁癖：MCP 驱动的运行常常没有 roundId，
        // 于是 host_grant 的 `run_id=?` 条件在两条运行里都是空串 —— "本任务内记住"
        // 变成"跨任务记住"，且 run 结束清理（`cleanup_run_grants`）因空键被整段跳过。
        // 取不到 run 作用域时留 None/空，由 `host::authz` 的空键闸拒做授权匹配。
        let audit_run_id = crate::agent::events::current_run_id();
        // Host 授权域分流（设计稿 §7.9）：host__* 走 HostAuthz（独立授权域）——
        // 绝不触碰本地 policy.rs 信号与 grants。三态：Proceed / Denied / NeedApproval。
        let mut host_denied: Option<String> = None;
        let mut host_sensitive = false;
        let mut host_approval_req: Option<ApprovalRequest> = None;
        if tool.authz_domain() == crate::agent::engine::tools::AuthzDomain::Host {
            match crate::host::authz::gate_tool_call(
                app,
                &cfg.agent_id,
                cfg.session_id.as_deref(),
                &audit_run_id,
                &tool_name,
                &args,
            )
            .await
            {
                crate::host::authz::GateOutcome::Proceed(_) => {}
                crate::host::authz::GateOutcome::Denied(reason) => host_denied = Some(reason),
                crate::host::authz::GateOutcome::NeedApproval(req) => {
                    host_sensitive = true;
                    host_approval_req = Some(req);
                }
            }
        }

        // 判据唯一收口点（`hitl::gate`），两步串成一条链：
        //  ① `decide`：运行模式 × 工具声明的副作用档位——只看**能力**；
        //  ② `escalate`：现场目标落在哪——只看**位置**。
        // 取代 `check_permission`（收着 args 却从不看它）与散在三处的关键词词表。
        // 三种裁决：Execute 直接干；Ask 走下面的审批挂起；Refuse 回灌原因给模型（只读规划档）。
        let mut gate = crate::agent::hitl::gate::decide(cfg.run_mode, tool.effect(), &tool_name);
        if matches!(gate, crate::agent::hitl::gate::Gate::Refuse(_)) {
            tracing::info!("[agent] tool_round: 模式 {} 拒绝 {}（档位 {}）",
                cfg.run_mode.as_str(), tool_name, tool.effect().as_str());
        }
        // 真机教训（2026-09-17 首轮验收）：write_file 属静态敏感工具，若只在「静态未拦」时才
        // 评估目标，受控档写 .env / .github/workflows 会静默通过。现在升档对**一切**有边映射的
        // 工具评估，且不再要求存在授权集——过去"没有授权集就整段跳过位置判定"，
        // 小分队场景正是那个盲区。
        // 插件 custom__* 无边映射，天然不参与位置判定（恒审批语义保留）。
        let mut policy_approval: Option<String> = None; // 命中原因（审批卡 reason）
        // B03·F-T6-08（拒绝短路）：本工具本次调用的目标键。命中「用户已拒绝」集合时
        // 不弹卡、不执行，直接回"用户已拒绝"——用户的"不"要被记住，同一个被拦动作
        // 不该换着工具重试到预算耗尽。集合是 run 级（ToolContext.refused_targets），
        // 下次任务重新问；键 = (tool_name, target)，target 取 tool_path 口径
        // （与卡片展示的"目标"同一来源，write/edit/delete 的 path、execute 的 command 都算）。
        let short_circuit_reason =
            refusal_short_circuit(&ctx.refused_targets, &tool_name, &args);
        // host__* 已走 HostAuthz（上方分流），跳过本地位置判定与本地审批分支。
        if short_circuit_reason.is_none()
            && host_denied.is_none()
            && host_approval_req.is_none()
            && matches!(gate, crate::agent::hitl::gate::Gate::Execute)
        {
            let edge = beh.op.and_then(crate::agent::engine::policy::EdgeOp::from_op_str);
            if let Some(esc) = crate::agent::hitl::gate::escalate(
                cfg.run_mode,
                &tool_name,
                edge,
                &args,
                cfg.workspace.as_deref(),
            ) {
                // 目标落在危险位置是**现场事实**，与这一步最后有没有真被执行无关——
                // 恢复面板的分档要用它，所以先记再判。
                risk_target = true;
                // 过去这里还有一层"命中信号但已在本任务内记住授权 → 免打扰放行"，
                // 那个键是信号粒度、不含参数，等于按名字放过整类操作，已撤销。
                tracing::info!("[agent] tool_round: 现场升档（弹审批）：{}", esc.reason);
                gate = crate::agent::hitl::gate::Gate::Ask(esc.reason.clone());
                policy_approval = Some(esc.reason);
            }
        }
        // B03·F-T6-07（卡片解释粒度）：判定不变，理由取**更具体那条**。
        // `decide()` 因档位直接判 Ask 时（受控档 OutsideWrite 等），过去位置信号根本没算，
        // 卡片只能说"写落在工作区之外或不可静态证明边界"——删工作区内的 Cargo.lock
        // 会被讲成"工作区之外"，用户照着卡片找不到原因。现在 Ask 时也评一次位置信号：
        // 命中就用信号理由（[lock:cargo.lock] 这类精确点名）覆盖矩阵粗文案；不命中维持原判。
        // 判定（拦不拦）一字不动——改的只是解释来源。
        if let crate::agent::hitl::gate::Gate::Ask(reason) = &mut gate {
            if policy_approval.is_none() && short_circuit_reason.is_none() {
                if let Some(edge) = beh.op.and_then(crate::agent::engine::policy::EdgeOp::from_op_str) {
                    let targets = crate::agent::engine::policy::edge_targets(edge, &args);
                    if let Some(hit) = crate::agent::engine::policy::evaluate_edge(
                        edge,
                        &targets,
                        cfg.workspace.as_deref(),
                    ) {
                        *reason = if hit.pattern == crate::agent::engine::policy::OUTSIDE_WORKSPACE_SIGNAL {
                            format!(
                                "{tool_name} 的目标 {} 越出了授权工作区（根：{}）。模式「{}」按能力档位要点头，但越过边界这一次要你点头",
                                hit.target,
                                cfg.workspace.as_deref().unwrap_or("未绑定"),
                                cfg.run_mode.label()
                            )
                        } else {
                            format!(
                                "{tool_name} 的目标 {} 命中受保护信号 [{}:{}]。模式「{}」按能力档位要点头，但这一次要你点头",
                                hit.target, hit.category, hit.pattern, cfg.run_mode.label()
                            )
                        };
                        tracing::info!(
                            "[agent] tool_round: Ask 理由被位置信号覆盖（F-T6-07）：{}",
                            reason
                        );
                    }
                }
            }
        }
        let sensitive = matches!(gate, crate::agent::hitl::gate::Gate::Ask(_)) || host_sensitive;
        // 分档信号补上另一半：模式判成"要点头"的动作本身就是越界或证明不了边界
        // （OutsideWrite / External / Unknown），不必等 escalate——escalate 只在
        // 矩阵放行时才评估，只看 Ask 又漏掉命中受保护路径的那一半。
        if matches!(gate, crate::agent::hitl::gate::Gate::Ask(_)) {
            risk_target = true;
        }
        // 一行式工具行元数据：操作类型 + 目标路径（执行前即可确定；行数在执行后 diff 得出）。
        let op = beh.op;
        let path_arg = tool_path(&args);
        events::emit_tool_started(app, &ToolStep {
            call_id: step_id.clone(),
            tool_name: tool_name.clone(),
            status: "running".into(),
            sensitive,
            args: Some(serde_json::to_string(&args).unwrap_or_default()),
            result: None,
            duration_ms: None,
            created_at: now_ms(),
            step: Some(current_step),
            op: op.map(|s| s.to_string()),
            path: path_arg.clone(),
            lines_added: None,
            lines_removed: None,
        });

        // 只读规划档的拒绝：不弹卡、不执行，把原因作为工具结果回灌——模型需要知道
        // "这一轮只许看和想"，否则会反复重试同一动作直到熔断。
        // B03：用户已拒绝的同一目标走同一条回灌通道（短路在审批分支之前——
        // 不弹卡、不广播、不挂台账），但语义不同：连续第 2 次短路要终止本步骤
        // 进恢复面板（模型已明确被告知一次还硬试，就是在烧轮次）。
        if let Some(sc_reason) = &short_circuit_reason {
            short_circuit_count += 1;
            events::emit_tool_finished(app, &ToolStep {
                call_id: step_id.clone(),
                tool_name: tool_name.clone(),
                status: "failed".into(),
                sensitive,
                args: Some(serde_json::to_string(&args).unwrap_or_default()),
                result: Some(sc_reason.clone()),
                duration_ms: None,
                created_at: now_ms(),
                step: Some(current_step),
                op: op.map(|s| s.to_string()),
                path: path_arg.clone(),
                lines_added: None,
                lines_removed: None,
            });
            messages.push(json!({
                "role": "tool",
                "tool_call_id": call_id,
                "content": sc_reason
            }));
            if short_circuit_count >= 2 {
                // 连续 2 次无视拒绝：本步骤按错误终止（last_err 驱动恢复面板），
                // 与"换工具重试 4-5 次"的旧行为分界。
                let note = format!(
                    "连续 2 次尝试已被用户拒绝的目标，本步骤终止；改用其他工具重试同一目标不会再被放行。"
                );
                iter_had_error = true;
                last_err = Some(note);
                break;
            }
            continue;
        }
        if let crate::agent::hitl::gate::Gate::Refuse(reason) = &gate {
            events::emit_tool_finished(app, &ToolStep {
                call_id: step_id.clone(),
                tool_name: tool_name.clone(),
                status: "failed".into(),
                sensitive,
                args: Some(serde_json::to_string(&args).unwrap_or_default()),
                result: Some(reason.clone()),
                duration_ms: None,
                created_at: now_ms(),
                step: Some(current_step),
                op: op.map(|s| s.to_string()),
                path: path_arg.clone(),
                lines_added: None,
                lines_removed: None,
            });
            messages.push(json!({
                "role": "tool",
                "tool_call_id": call_id,
                "content": reason
            }));
            continue;
        }
        tracing::info!(
            "[agent] tool_round: 审批门禁检查 agent={} tool={} sensitive={} auto_exec={}",
            cfg.agent_id, tool_name, sensitive, cfg.run_mode.as_str(),
        );
        // Host 拒绝：结构化原因直达 LLM（不计入熔断连续错误，属「用户/策略拒绝」语义）。
        if let Some(reason) = host_denied {
            events::emit_tool_finished(app, &ToolStep {
                call_id: step_id.clone(),
                tool_name: tool_name.clone(),
                status: "failed".into(),
                sensitive,
                args: Some(serde_json::to_string(&args).unwrap_or_default()),
                result: Some(reason.clone()),
                duration_ms: None,
                created_at: now_ms(),
                step: Some(current_step),
                op: op.map(|s| s.to_string()),
                path: path_arg.clone(),
                lines_added: None,
                lines_removed: None,
            });
            messages.push(json!({
                "role": "tool",
                "tool_call_id": call_id,
                "content": reason
            }));
            continue;
        }

        // Host 挂起：弹 host 审批卡（ApprovalManager 同通道，前端按 domain=host 分型渲染）。
        if let Some(req) = host_approval_req.take() {
            // 先注册后广播（2026-10-01 复盘 P4）、成员事件分流、台账置挂起态，
            // 全部收在 `await_approval` 里（三处审批共用一条）。
            let suspended = approval.suspend(req.clone()).await;
            let skip_note = approval_skip_note(approval.is_member());
            let host_outcome = await_approval(app, approval, &req, suspended, "Host").await;
            match &host_outcome {
                ApprovalOutcome::Approve => {}
                ApprovalOutcome::Takeover(g) => takeover_notes.push(g.clone()),
                ApprovalOutcome::Skip => {
                    // 用户明确说算了：本工具不执行，整步继续（下一步未必需要它）。
                    // B03·F-T6-08：**记住拒绝**（不是 M1-3③ 撤掉的那套"记住授权"）——
                    // run 级集合记下 (tool, target)，同目标第二次命中直接短路不弹卡。
                    if let Some(t) = &path_arg {
                        if let Ok(mut s) = ctx.refused_targets.lock() {
                            s.insert((tool_name.clone(), t.clone()));
                        }
                    }
                    record_unexecuted_tool(
                        app,
                        &UnexecutedTool {
                            step_id: &step_id,
                            tool_name: &tool_name,
                            call_id: &call_id,
                            args: &args,
                            sensitive,
                            current_step,
                            op,
                            path_arg: &path_arg,
                        },
                        messages,
                        format!("{tool_name} 未获授权，本步骤已跳过"),
                        skip_note,
                    );
                    continue;
                }
                ApprovalOutcome::Timeout(why) => {
                    // 根本没收到人工决策：等到超时，或审批通道被任务停止/窗口关闭撤走。
                    // 按**拒绝**处理并终止整步——没人看着的时候让模型换个工具接着试，
                    // 就是无人值守地烧钱，而这正是过去把它混进 Skip 的代价（M1-3③ 第 3 步）。
                    let note =
                        format!("未获人工决策（{why}），本步骤已终止；不要改用其他工具重试这一步");
                    record_unexecuted_tool(
                        app,
                        &UnexecutedTool {
                            step_id: &step_id,
                            tool_name: &tool_name,
                            call_id: &call_id,
                            args: &args,
                            sensitive,
                            current_step,
                            op,
                            path_arg: &path_arg,
                        },
                        messages,
                        format!("{tool_name} 未获人工决策（{why}），本步骤终止"),
                        &note,
                    );
                    iter_had_error = true;
                    last_err = Some(note);
                    break;
                }
                ApprovalOutcome::Cancelled(why) => {
                    // M1-B：取消 ≠ 跳过。用户点的是「停止整个任务」，不是"这一步算了继续下一步"，
                    // 所以三处区别必须留住：
                    //  ① degrade 传空 → 不写降级名单（否则台账把停止记成"跳过了一步"，
                    //     终态被推成 partial / completed_with_skips）；
                    //  ② 仍回灌 tool 消息（assistant.tool_calls 后必须跟对应 tool 消息）；
                    //  ③ 带 cancelled 出栈 → run_subtask 按取消收口，不再弹恢复卡追问用户。
                    record_unexecuted_tool(
                        app,
                        &UnexecutedTool {
                            step_id: &step_id,
                            tool_name: &tool_name,
                            call_id: &call_id,
                            args: &args,
                            sensitive,
                            current_step,
                            op,
                            path_arg: &path_arg,
                        },
                        messages,
                        String::new(),
                        &format!("任务已取消（{why}），本步骤未执行"),
                    );
                    round_cancelled = true;
                    break;
                }
            }
        }

        if let Some(reason) = policy_approval {
            // 现场升档命中：硬门禁审批。要不要问只由"模式 × 档位 × 目标位置"决定，
            // 不再看任何全局布尔，也不再看本任务内记过的授权。
            let approval_id = format!("ap-{}-{}", cfg.agent_id, step_id);
            let req = ApprovalRequest {
                approval_id: approval_id.clone(),
                tool_name: tool_name.clone(),
                description: format!("智能体请求执行命中风险策略的操作：{}", tool_name),
                args: serde_json::to_string(&args).unwrap_or_default(),
                kind: detect_kind(&tool_name, &args),
                // T1⑤：helper 文案跟着改准。原先写死「该操作命中敏感路径特征」，
                // 但现场升档有两类原因——越出工作区 / 命中受保护路径，前者跟"敏感路径特征"无关。
                // 具体是哪一类由下面的 reason 给出（那里已按真机反馈分开措辞），这里只做中性概括。
                hint: Some("这一步要动到工作区之外，或落在受保护的位置上。拒绝可填写原因引导纠偏。".into()),
                reason: Some(reason),
                // 本地域不再有"记住这条授权"这回事：grant_key 恒空，前端的记住勾选
                // 随之为空。host 域用自己的授权表，走另一条分支。
                grant_key: None,
                domain: None,
                host_meta: None,
                run_id: Some(audit_run_id.clone()),
            };
            // 先注册后广播 + 成员事件分流 + 台账挂起态，语义同上方 Host 挂起点（走同一条 helper）。
            let suspended = approval.suspend(req.clone()).await;
            let skip_note = approval_skip_note(approval.is_member());
            // 超时/停止与既有语义一致：走 Skip 分支（详见静态敏感块注释）。
            let approval_outcome = await_approval(app, approval, &req, suspended, "策略").await;
            match &approval_outcome {
                ApprovalOutcome::Approve => {}
                ApprovalOutcome::Takeover(g) => {
                    takeover_notes.push(g.clone());
                }
                ApprovalOutcome::Skip => {
                    // 用户明确说算了：本工具不执行，整步继续（下一步未必需要它）。
                    // B03·F-T6-08：记住拒绝（策略卡同 Host/静态敏感两处——
                    // auto 档的 edit_file/delete_path 走的正是这张卡，漏记这处
                    // = 同目标重试永远重新弹卡，实测 auto 档 10 张卡对应 2 个动作）。
                    if let Some(t) = &path_arg {
                        if let Ok(mut s) = ctx.refused_targets.lock() {
                            s.insert((tool_name.clone(), t.clone()));
                        }
                    }
                    record_unexecuted_tool(
                        app,
                        &UnexecutedTool {
                            step_id: &step_id,
                            tool_name: &tool_name,
                            call_id: &call_id,
                            args: &args,
                            sensitive,
                            current_step,
                            op,
                            path_arg: &path_arg,
                        },
                        messages,
                        format!("{tool_name} 未获授权，本步骤已跳过"),
                        skip_note,
                    );
                    continue;
                }
                ApprovalOutcome::Timeout(why) => {
                    // 根本没收到人工决策：等到超时，或审批通道被任务停止/窗口关闭撤走。
                    // 按**拒绝**处理并终止整步——没人看着的时候让模型换个工具接着试，
                    // 就是无人值守地烧钱，而这正是过去把它混进 Skip 的代价（M1-3③ 第 3 步）。
                    let note =
                        format!("未获人工决策（{why}），本步骤已终止；不要改用其他工具重试这一步");
                    record_unexecuted_tool(
                        app,
                        &UnexecutedTool {
                            step_id: &step_id,
                            tool_name: &tool_name,
                            call_id: &call_id,
                            args: &args,
                            sensitive,
                            current_step,
                            op,
                            path_arg: &path_arg,
                        },
                        messages,
                        format!("{tool_name} 未获人工决策（{why}），本步骤终止"),
                        &note,
                    );
                    iter_had_error = true;
                    last_err = Some(note);
                    break;
                }
                ApprovalOutcome::Cancelled(why) => {
                    // M1-B：取消 ≠ 跳过。用户点的是「停止整个任务」，不是"这一步算了继续下一步"，
                    // 所以三处区别必须留住：
                    //  ① degrade 传空 → 不写降级名单（否则台账把停止记成"跳过了一步"，
                    //     终态被推成 partial / completed_with_skips）；
                    //  ② 仍回灌 tool 消息（assistant.tool_calls 后必须跟对应 tool 消息）；
                    //  ③ 带 cancelled 出栈 → run_subtask 按取消收口，不再弹恢复卡追问用户。
                    record_unexecuted_tool(
                        app,
                        &UnexecutedTool {
                            step_id: &step_id,
                            tool_name: &tool_name,
                            call_id: &call_id,
                            args: &args,
                            sensitive,
                            current_step,
                            op,
                            path_arg: &path_arg,
                        },
                        messages,
                        String::new(),
                        &format!("任务已取消（{why}），本步骤未执行"),
                    );
                    round_cancelled = true;
                    break;
                }
            }
        } else if sensitive && host_denied.is_none() && host_approval_req.is_none() {
            // M1-2：这里**不再看 auto_tool_exec_mode**——要不要问已经由"模式 × 档位"决定，
            // 再叠一个全局布尔就是"六个默认值都向着不打断"里的一个。
            // 旧布尔为 1 的角色已由 schema v43 回填成 workspace_auto，语义不丢。
            let approval_id = format!("ap-{}-{}", cfg.agent_id, step_id);
            let req = ApprovalRequest {
                approval_id: approval_id.clone(),
                tool_name: tool_name.clone(),
                // 审批卡必须回答"为什么要问我"：直接带判定原因，而不是又拼一句模板。
                description: match &gate {
                    crate::agent::hitl::gate::Gate::Ask(r) => r.clone(),
                    _ => format!("智能体请求执行敏感操作：{}", tool_name),
                },
                args: serde_json::to_string(&args).unwrap_or_default(),
                kind: detect_kind(&tool_name, &args),
                hint: Some("请在弹窗中允许或拒绝（拒绝可填写原因引导纠偏）".into()),
                reason: None,
                grant_key: None,
                domain: None,
                host_meta: None,
                run_id: Some(audit_run_id.clone()),
            };
            // 先注册后广播 + 成员事件分流 + 台账挂起态，语义同上方两处挂起点（走同一条 helper）。
            // 审批挂起设独立超时，避免用户不点弹窗导致任务永久挂起。
            // 超时与「停止」(`cancel_all` drop Sender) 都走拒绝分支，不新增状态通路。
            let suspended = approval.suspend(req.clone()).await;
            let skip_note = approval_skip_note(approval.is_member());
            let approval_outcome = await_approval(app, approval, &req, suspended, "敏感操作").await;
            // 审批决策分流：批准/接管→继续执行；跳过→记 skipped 并继续后续步骤。
            match &approval_outcome {
                ApprovalOutcome::Approve => {}
                ApprovalOutcome::Takeover(g) => {
                    takeover_notes.push(g.clone());
                }
                ApprovalOutcome::Skip => {
                    // 用户明确说算了：本工具不执行，整步继续（下一步未必需要它）。
                    // B03·F-T6-08：记住拒绝（run 级短路集合，同上两处 Skip 分支）。
                    if let Some(t) = &path_arg {
                        if let Ok(mut s) = ctx.refused_targets.lock() {
                            s.insert((tool_name.clone(), t.clone()));
                        }
                    }
                    record_unexecuted_tool(
                        app,
                        &UnexecutedTool {
                            step_id: &step_id,
                            tool_name: &tool_name,
                            call_id: &call_id,
                            args: &args,
                            sensitive,
                            current_step,
                            op,
                            path_arg: &path_arg,
                        },
                        messages,
                        format!("{tool_name} 未获授权，本步骤已跳过"),
                        skip_note,
                    );
                    continue;
                }
                ApprovalOutcome::Timeout(why) => {
                    // 根本没收到人工决策：等到超时，或审批通道被任务停止/窗口关闭撤走。
                    // 按**拒绝**处理并终止整步——没人看着的时候让模型换个工具接着试，
                    // 就是无人值守地烧钱，而这正是过去把它混进 Skip 的代价（M1-3③ 第 3 步）。
                    let note =
                        format!("未获人工决策（{why}），本步骤已终止；不要改用其他工具重试这一步");
                    record_unexecuted_tool(
                        app,
                        &UnexecutedTool {
                            step_id: &step_id,
                            tool_name: &tool_name,
                            call_id: &call_id,
                            args: &args,
                            sensitive,
                            current_step,
                            op,
                            path_arg: &path_arg,
                        },
                        messages,
                        format!("{tool_name} 未获人工决策（{why}），本步骤终止"),
                        &note,
                    );
                    iter_had_error = true;
                    last_err = Some(note);
                    break;
                }
                ApprovalOutcome::Cancelled(why) => {
                    // M1-B：取消 ≠ 跳过。用户点的是「停止整个任务」，不是"这一步算了继续下一步"，
                    // 所以三处区别必须留住：
                    //  ① degrade 传空 → 不写降级名单（否则台账把停止记成"跳过了一步"，
                    //     终态被推成 partial / completed_with_skips）；
                    //  ② 仍回灌 tool 消息（assistant.tool_calls 后必须跟对应 tool 消息）；
                    //  ③ 带 cancelled 出栈 → run_subtask 按取消收口，不再弹恢复卡追问用户。
                    record_unexecuted_tool(
                        app,
                        &UnexecutedTool {
                            step_id: &step_id,
                            tool_name: &tool_name,
                            call_id: &call_id,
                            args: &args,
                            sensitive,
                            current_step,
                            op,
                            path_arg: &path_arg,
                        },
                        messages,
                        String::new(),
                        &format!("任务已取消（{why}），本步骤未执行"),
                    );
                    round_cancelled = true;
                    break;
                }
            }
        }

        // 文件变更类工具：执行前把目标解析成绝对路径并抄下原文，执行后对比得出增删行数
        // 与逐块改动（前端工具行 +N/-M，逐块台账见 `agent::change`）。
        //
        // 路径只解析一次（原来前后各调一次 PathGuard::check，也就是两次 canonicalize）：
        // 台账要按路径分组、撤销要按路径查后续改动，前后各解析一遍会把同一个文件
        // 记成两个 key（文件存在时带 `\\?\` 前缀、新建时不带）。
        let diff_target: Option<std::path::PathBuf> = if beh.file_mutating {
            path_arg
                .as_deref()
                .and_then(|p| crate::agent::engine::tools::PathGuard::check(p, ctx).ok())
        } else {
            None
        };
        let before_snapshot = crate::agent::change::read_before(diff_target.as_deref());
        // 执行工具（台账 D5：注入本次调用的 call_id——host__exec 流式输出事件据此
        // 关联前端工具步骤卡片；其余工具忽略该字段，零影响）
        let call_ctx = ToolContext {
            call_id: Some(call_id.clone()),
            ..ctx.clone()
        };
        let t0 = Instant::now();
        let result = tool.execute(args.clone(), &call_ctx).await;
        let (status, result_text) = match &result {
            Ok(s) => {
                iter_had_success = true;
                ("success".into(), truncate_tool_output(s.as_str()))
            }
            Err(ToolError::InvalidArgs(m)) => {
                // InvalidArgs 计入连续错误序列（死循环高风险）。
                iter_had_error = true;
                let t = truncate_tool_output(m.as_str());
                last_err = Some(t.clone());
                last_failed_command = tool_command(&args);
                ("failed".into(), t)
            }
            Err(ToolError::ExecutionFailed(m)) | Err(ToolError::PermissionDenied(m)) => {
                // 真实执行失败 / 权限被拒：同样计入连续错误序列，驱动 pipeline 熔断。
                // 注：审批「用户拒绝」走上方 L573 的 `continue`，不经过此分支，不会被误熔断。
                iter_had_error = true;
                let t = truncate_tool_output(m.as_str());
                last_err = Some(t.clone());
                last_failed_command = tool_command(&args);
                ("failed".into(), t)
            }
        };
        // 精确 diff：文件变更类工具对比执行前后，得出 +N/-M（后端 LCS，非前端估算），
        // 顺手把这次改动落进逐块台账 `agent_run_change`（T3-b）。落库失败只 warn。
        let (lines_added, lines_removed) = if beh.file_mutating {
            crate::agent::change::record_after(
                app,
                &tool_name,
                op,
                diff_target.as_deref(),
                before_snapshot.as_ref(),
            )
            .await
        } else {
            (None, None)
        };
        // 文件变更类工具：收集实际触碰过的路径，供接管面板「已改文件」区展示（2b-2）。
        if beh.file_mutating {
            if let Some(p) = &path_arg {
                iter_changed_files.insert(p.clone());
            }
            // B01：写类工具动过的路径，运行级内容缓存与本步读集同时失效——
            // 改完再读必须看到新内容，短标记不得对已变更文件撒谎。
            if let Some(dt) = &diff_target {
                if let Some(cache) = &ctx.read_cache {
                    cache.invalidate(dt);
                }
                if let Ok(mut s) = ctx.step_reads.lock() {
                    s.remove(dt);
                }
            }
        }
        // 文件读取类工具（read_file）：执行成功后收集实际读过的路径，阶段二图驱动写 `Read` 边。
        if beh.file_reading && result.is_ok() {
            if let Some(p) = &path_arg {
                iter_read_files.insert(p.clone());
            }
        }
        // B01：本轮工具形态分类（供 `cache_hit_only` 判定）。
        if beh.file_reading {
            iter_read_calls += 1;
            if result.is_ok()
                && tool_name == "native__read_file"
                && result_text.starts_with(crate::agent::engine::native::READ_REPEAT_MARK)
            {
                iter_read_cache_hits += 1;
            }
        } else {
            iter_other_tools += 1;
        }
        // 工具输出流现由 `ctx.run_outcomes`（含 stdout 与退出码）统一收集，
        // 供 `run_subtask` 传给校验器（command_succeeded / stdout_contains），此处不再重复聚合。
        events::emit_tool_finished(app, &ToolStep {
            call_id: step_id.clone(),
            tool_name: tool_name.clone(),
            status,
            sensitive,
            args: Some(serde_json::to_string(&args).unwrap_or_default()),
            result: Some(result_text.clone()),
            duration_ms: Some(t0.elapsed().as_millis() as u64),
            created_at: now_ms(),
            step: Some(current_step),
            op: op.map(|s| s.to_string()),
            path: path_arg.clone(),
            lines_added,
            lines_removed,
        });
        tracing::info!(
            "[agent] tool_round[{}]: {} ok={} 耗时={}ms step={} 结果={}",
            call_id,
            tool_name,
            result.is_ok(),
            t0.elapsed().as_millis(),
            current_step,
            clip(&result_text, 400),
        );
        messages.push(json!({
            "role": "tool",
            "tool_call_id": call_id,
            "content": result_text
        }));
    }

    // T5-b 第 5 步：整轮的 tool 结果都齐了，才把用户在这轮里补的话插进去。
    // 位置与去重都收在这里，循环体内不再有任何 user 消息落点（机检
    // `user_guidance_is_appended_only_after_the_tool_call_loop` 钉的就是这条边界）。
    for msg in takeover_user_msgs(&takeover_notes) {
        messages.push(json!({ "role": "user", "content": msg }));
    }

    ToolRoundStats {
        had_success: iter_had_success,
        had_error: iter_had_error,
        cancelled: round_cancelled,
        last_error: last_err,
        last_failed_command,
        risk_target,
        changed_files: iter_changed_files,
        read_files: iter_read_files,
        cache_hit_only: !round_cancelled
            && !iter_had_error
            && iter_other_tools == 0
            && iter_read_calls > 0
            && iter_read_cache_hits == iter_read_calls,
    }
}

/* ----------------------------- LLM 调用 ----------------------------- */


/// 工具返回结果物理硬截断：超出 `MAX_TOOL_OUTPUT_LENGTH` 字符时截断并追加系统后缀，
/// 防止超大输出撑爆上下文、无谓消耗 Token。
fn truncate_tool_output(s: &str) -> String {
    if s.chars().count() <= MAX_TOOL_OUTPUT_LENGTH {
        return s.to_string();
    }
    let mut t: String = s.chars().take(MAX_TOOL_OUTPUT_LENGTH).collect();
    t.push_str(
        "...[Output Truncated: Exceeded 15000 characters. Please use tools like 'grep' or 'head' to filter specific information]",
    );
    t
}

fn detect_kind(tool_name: &str, args: &Value) -> String {
    if tool_name.contains("edit_file") {
        "edit_file".into()
    } else if tool_name.contains("execute_command") {
        "execute_command".into()
    } else {
        // 把 path/command 等字段透传给前端做友好展示
        let _ = args;
        "other".into()
    }
}

/// 把本轮捕获的接管指示渲染成待注入的 user 消息：去空白、按内容去重、保序（T5-b 第 5 步）。
///
/// 抽成纯函数是为了让"同一条指示一轮只说一次"这件事能被单测钉住——挂在这条链上的
/// 行为测试需要 AppHandle 与一张真审批卡，源码扫描又只能证明"没别的地方插话"，
/// 证明不了去重真的发生。
fn takeover_user_msgs(notes: &[String]) -> Vec<String> {
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    notes
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .filter(|s| seen.insert((*s).to_string()))
        .map(crate::agent::engine::guidance::format_guidance_user_msg)
        .collect()
}

#[cfg(test)]
mod t5b_tests {
    use super::*;

    /// 判别性判据（同一条指示在一轮里说了两次 vs 说了两句不同的话，答案必须不同）：
    /// 重复的必须塌成一条，不重复的必须一条不少。
    #[test]
    fn identical_takeover_notes_collapse_but_distinct_ones_do_not() {
        let dup = takeover_user_msgs(&[
            "先别动配置文件".to_string(),
            "先别动配置文件".to_string(),
        ]);
        assert_eq!(dup.len(), 1, "同一轮里同一段指示只许注入一次");
        let two = takeover_user_msgs(&[
            "先别动配置文件".to_string(),
            "改用 pytest 跑".to_string(),
        ]);
        assert_eq!(two.len(), 2, "两句不同的指示不许被去重吃掉");
        assert!(
            two[0].contains("先别动配置文件") && two[1].contains("改用 pytest 跑"),
            "顺序必须按用户说的先后，不能倒过来"
        );
    }

    #[test]
    fn blank_takeover_notes_are_not_injected_as_empty_turns() {
        // 审批卡上选了「接管并继续」但没填内容：空串进上下文只会让模型看到一句废话。
        assert!(takeover_user_msgs(&[]).is_empty());
        assert!(takeover_user_msgs(&["   ".to_string(), "\n".to_string()]).is_empty());
    }

    /// 机检（§8 第 3 条，防 P10 那类"换个地方再犯"）：
    /// **用户的话只能落在整轮 tool 结果之后**，不许再插回工具调用序列中间。
    /// 判据取源码形状——这条链上没有任何单元测试能构造出"一张真审批卡 + 并行 tool_calls"，
    /// 而回归恰恰发生在有人把 push 挪回循环体里的那一刻。
    #[test]
    fn user_guidance_is_appended_only_after_the_tool_call_loop() {
        let shipped = include_str!("tool_round.rs").split("#[cfg(test)]").next().unwrap_or("");
        let loop_at = shipped
            .find("for tc in &outcome.tool_calls {")
            .expect("找不到工具调用循环，扫描锚已失效");
        let after_loop_at = shipped
            .find("// T5-b 第 5 步：整轮的 tool 结果都齐了")
            .expect("找不到循环后的注入块，扫描锚已失效");
        assert!(after_loop_at > loop_at, "注入块必须排在循环之后");
        let loop_body = &shipped[loop_at..after_loop_at];
        assert_eq!(
            loop_body.matches("\"role\": \"user\"").count(),
            0,
            "工具调用循环体内又出现了 user 消息落点：那会把话插进 assistant(tool_calls) 与它的 tool 结果之间"
        );
        // 循环之后只有一处 user 落点（多一处就是有人另开了一条注入通道）
        let tail = &shipped[after_loop_at..];
        assert_eq!(
            tail.matches("\"role\": \"user\"").count(),
            1,
            "循环后的 user 注入出处应正好一处"
        );
        // 文案出处唯一：guidance::format_guidance_user_msg（信箱与接管共用一份，不分叉）
        assert!(
            shipped.contains("crate::agent::engine::guidance::format_guidance_user_msg"),
            "接管指示应复用信箱那份文案，别再拼一条"
        );
    }
}


#[cfg(test)]
mod b03_short_circuit_tests {
    use super::*;

    /// B03 类 G 机检（F-T6-08 拒绝短路）：同 run 同目标第二次命中必须给出"已拒绝"文案、
    /// 没拒绝过必须放行。反向验证：去掉 record（Skip 分支不写集合）后第二次也回 None，
    /// 该断言即红——判据有判别力。
    #[test]
    fn second_attempt_of_refused_target_short_circuits() {
        let refused = std::sync::Mutex::new(std::collections::HashSet::new());
        let args = serde_json::json!({ "path": ".env", "content": "X=1" });

        // 未拒绝过：放行（None）
        assert!(refusal_short_circuit(&refused, "native__write_file", &args).is_none());

        // 模拟 Skip 分支记录拒绝
        refused
            .lock()
            .unwrap()
            .insert(("native__write_file".to_string(), ".env".to_string()));

        let msg = refusal_short_circuit(&refused, "native__write_file", &args)
            .expect("已拒绝的目标第二次必须短路");
        assert!(msg.contains("拒绝过"), "文案要点明这是用户拒绝的结果：{msg}");
        assert!(msg.contains(".env"), "文案要点名目标：{msg}");

        // 换工具动同一目标：**也要拦**（键含 tool_name——但 F-T6-08 的现场是换工具重试，
        // 这里记录"write_file+target"只拦 write_file 本身；换 edit_file 是另一次询问，
        // 但它也会弹卡被拒、随后进集合——收敛是逐工具的，不是一次全拦。逐工具收敛
        // 与"拒绝不改变判定"一致：不扩大拦截面，只消灭同一动作的重复打扰。）
        assert!(refusal_short_circuit(&refused, "native__edit_file", &args).is_none());

        // 反向判别力：不同目标不受影响
        let other = serde_json::json!({ "path": "README.md", "content": "x" });
        assert!(refusal_short_circuit(&refused, "native__write_file", &other).is_none());
    }

    /// B03 类 G 机检的另一半（源码形状）：Skip 分支（三处审批共用）都必须写 refused_targets——
    /// 有人删掉任何一处的记录，"记住拒绝"就漏了一路。参照
    /// `user_guidance_is_appended_only_after_the_tool_call_loop` 的写法。
    #[test]
    fn every_approval_skip_branch_records_the_refusal() {
        let shipped = include_str!("tool_round.rs").split("#[cfg(test)]").next().unwrap_or("");
        let count = shipped.matches("refused_targets").count();
        // 1 处 ToolContext 字段定义在 tools.rs 不算；tool_round 内 = 短路判定调用 1 +
        // 三处 Skip 分支记录 3 = 至少 4 处。
        assert!(
            count >= 4,
            "refused_targets 在 tool_round 只出现 {count} 处——三处审批 Skip 分支（Host/策略/静态敏感）\
必须各有一处记录拒绝，短一处就是漏记住用户的\"不\""
        );
        // 短路判定必须出现在循环体内、两处审批广播之前（先查集合再弹卡）。
        let loop_at = shipped
            .find("for tc in &outcome.tool_calls {")
            .expect("找不到工具调用循环");
        let sc_at = shipped
            .find("let short_circuit_reason =")
            .expect("找不到短路判定");
        let first_card_at = shipped
            .find("await_approval(app, approval, &req, suspended, \"Host\")")
            .expect("找不到第一处审批广播");
        assert!(
            loop_at < sc_at && sc_at < first_card_at,
            "短路判定必须在循环内、任何审批广播之前（先查集合，再决定弹不弹卡）"
        );
    }

    /// B03 类 F 机检（F-T6-07 卡片解释粒度）：decide 判 Ask 时位置信号也要算，
    /// 理由取更具体那条。源码形状：理由覆盖块在 sensitive 计算之前、包含 evaluate_edge；
    /// 判定不变的证据 = 覆盖只改 Ask 的 reason 字段，不改 gate 变体的构造。
    #[test]
    fn ask_reason_overrides_with_signal_hit() {
        let shipped = include_str!("tool_round.rs").split("#[cfg(test)]").next().unwrap_or("");
        let override_at = shipped
            .find("F-T6-07（卡片解释粒度）")
            .expect("找不到 Ask 理由覆盖块");
        let sensitive_at = shipped
            .find("let sensitive = matches!(gate")
            .expect("找不到 sensitive 计算");
        let decide_at = shipped
            .find("gate::decide(cfg.run_mode, tool.effect(), &tool_name)")
            .expect("找不到 decide 调用");
        assert!(
            decide_at < override_at && override_at < sensitive_at,
            "理由覆盖必须发生在 decide 之后、sensitive 计算之前（判定已定、解释已具名）"
        );
        let block = &shipped[override_at..sensitive_at];
        assert!(
            block.contains("evaluate_edge"),
            "覆盖块必须真的评估位置信号（evaluate_edge），不是又拼一句模板"
        );
        assert!(
            block.contains("*reason ="),
            "覆盖必须只改 reason 文案（*reason = …），不得改 gate 判定本身"
        );
    }
}
