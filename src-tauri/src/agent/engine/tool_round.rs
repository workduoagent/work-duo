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

/// 精确行级 diff（LCS）：返回 (新增行数, 删除行数)。
/// 规模保护：任一侧超过 4000 行时退化为「行数差」，避免 O(n*m) DP 抖动。
fn diff_line_counts(before: Option<&str>, after: Option<&str>) -> (u32, u32) {
    let b: Vec<&str> = before.map(|s| s.lines().collect()).unwrap_or_default();
    let a: Vec<&str> = after.map(|s| s.lines().collect()).unwrap_or_default();
    if b.is_empty() && a.is_empty() {
        return (0, 0);
    }
    if b.len() > 4000 || a.len() > 4000 {
        return (
            a.len().saturating_sub(b.len()) as u32,
            b.len().saturating_sub(a.len()) as u32,
        );
    }
    let n = b.len();
    let m = a.len();
    // dp[i][j] = b[i..] 与 a[j..] 的 LCS 长度
    let mut dp = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i][j] = if b[i] == a[j] {
                dp[i + 1][j + 1] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }
    let lcs = dp[0][0];
    ((m as u32).saturating_sub(lcs), (n as u32).saturating_sub(lcs))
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
    let mut iter_changed_files: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut iter_read_files: std::collections::HashSet<String> = std::collections::HashSet::new();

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
                cfg.round_id.as_deref().unwrap_or(""),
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
        // host__* 已走 HostAuthz（上方分流），跳过本地位置判定与本地审批分支。
        if host_denied.is_none()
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

        // 接管补充指示（审批 Takeover 时捕获，执行后注入下一轮 user 消息）
        let mut takeover_guidance: Option<String> = None;
        // 只读规划档的拒绝：不弹卡、不执行，把原因作为工具结果回灌——模型需要知道
        // "这一轮只许看和想"，否则会反复重试同一动作直到熔断。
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
            // 先注册后广播（2026-10-01 复盘 P4）：挂起表里已有 sender 再发事件，用户秒点
            // 批准不会命中「已失效」；已被策略短路（同工具记忆/无人值守低危）时不广播，
            // 否则会渲染一张永远无法决议的死卡。成员审批走独立事件通道并携带 squadId（P3）。
            let approval_id = req.approval_id.clone();
            let suspended = approval.suspend(req.clone()).await;
            if suspended.needs_emit {
                if let Some(sid) = approval.member_squad_id() {
                    events::emit_member_awaiting_approval(app, &req, sid);
                } else {
                    events::emit_awaiting_approval(app, &req);
                }
            }
            let skip_note = approval_skip_note(approval.is_member());
            let host_outcome: ApprovalOutcome = match timeout(
                Duration::from_secs(approval.approval_timeout_secs()),
                suspended.rx,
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
            tracing::info!("[agent] tool_round: Host 审批完成 approval_id={} outcome={:?}", approval_id, host_outcome);
            match &host_outcome {
                ApprovalOutcome::Approve => {}
                ApprovalOutcome::Takeover(g) => takeover_guidance = Some(g.clone()),
                ApprovalOutcome::Skip => {
                    // 用户明确说算了：本工具不执行，整步继续（下一步未必需要它）。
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
                run_id: cfg.round_id.clone(),
            };
            // 先注册后广播 + 成员事件分流，语义同上方 Host 挂起点（2026-10-01 复盘 P3/P4）。
            let suspended = approval.suspend(req.clone()).await;
            if suspended.needs_emit {
                if let Some(sid) = approval.member_squad_id() {
                    events::emit_member_awaiting_approval(app, &req, sid);
                } else {
                    events::emit_awaiting_approval(app, &req);
                }
            }
            let skip_note = approval_skip_note(approval.is_member());
            // 超时/停止与既有语义一致：走 Skip 分支（详见静态敏感块注释）。
            let approval_outcome: ApprovalOutcome = match timeout(
                Duration::from_secs(approval.approval_timeout_secs()),
                suspended.rx,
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
                "[agent] tool_round: 策略审批完成 approval_id={} outcome={:?}",
                approval_id, approval_outcome,
            );
            match &approval_outcome {
                ApprovalOutcome::Approve => {}
                ApprovalOutcome::Takeover(g) => {
                    takeover_guidance = Some(g.clone());
                }
                ApprovalOutcome::Skip => {
                    // 用户明确说算了：本工具不执行，整步继续（下一步未必需要它）。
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
                run_id: cfg.round_id.clone(),
            };
            // 先注册后广播 + 成员事件分流，语义同上方 Host 挂起点（2026-10-01 复盘 P3/P4）。
            let suspended = approval.suspend(req.clone()).await;
            if suspended.needs_emit {
                if let Some(sid) = approval.member_squad_id() {
                    events::emit_member_awaiting_approval(app, &req, sid);
                } else {
                    events::emit_awaiting_approval(app, &req);
                }
            }
            let skip_note = approval_skip_note(approval.is_member());
            // 审批挂起设独立超时，避免用户不点弹窗导致任务永久挂起。
            // 超时与「停止」(`cancel_all` drop Sender) 都走拒绝分支，不新增状态通路。
            // 三态：`Ok(Ok)`=前端决策；`Ok(Err)`=Sender 被 drop（停止触发，通道关闭）；
            // `Err`=超时（清理 pending 条目后自动拒绝）。
            let approval_outcome: ApprovalOutcome = match timeout(
                Duration::from_secs(approval.approval_timeout_secs()),
                suspended.rx,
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
                "[agent] tool_round: 审批完成 approval_id={} outcome={:?}",
                approval_id, approval_outcome,
            );
            // 审批决策分流：批准/接管→继续执行；跳过→记 skipped 并继续后续步骤。
            match &approval_outcome {
                ApprovalOutcome::Approve => {}
                ApprovalOutcome::Takeover(g) => {
                    takeover_guidance = Some(g.clone());
                }
                ApprovalOutcome::Skip => {
                    // 用户明确说算了：本工具不执行，整步继续（下一步未必需要它）。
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

        // 文件变更类工具：执行前快照原内容，执行后对比得出精确增删行数（前端工具行 +N/-M）。
        let before_snapshot: Option<String> = if beh.file_mutating {
            path_arg
                .as_deref()
                .and_then(|p| crate::agent::engine::tools::PathGuard::check(p, ctx).ok())
                .and_then(|abs| std::fs::read_to_string(abs).ok())
        } else {
            None
        };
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
        // 精确 diff：文件变更类工具对比执行前后快照，得出 +N/-M（后端 LCS，非前端估算）。
        let (lines_added, lines_removed) = if beh.file_mutating {
            let after_snapshot = path_arg
                .as_deref()
                .and_then(|p| crate::agent::engine::tools::PathGuard::check(p, ctx).ok())
                .and_then(|abs| std::fs::read_to_string(abs).ok());
            let (a, r) = diff_line_counts(before_snapshot.as_deref(), after_snapshot.as_deref());
            (Some(a), Some(r))
        } else {
            (None, None)
        };
        // 文件变更类工具：收集实际触碰过的路径，供接管面板「已改文件」区展示（2b-2）。
        if beh.file_mutating {
            if let Some(p) = &path_arg {
                iter_changed_files.insert(p.clone());
            }
        }
        // 文件读取类工具（read_file）：执行成功后收集实际读过的路径，阶段二图驱动写 `Read` 边。
        if beh.file_reading && result.is_ok() {
            if let Some(p) = &path_arg {
                iter_read_files.insert(p.clone());
            }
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
        // 接管并继续：把用户补充指示注入下一轮 user 消息，引导子任务重跑方向。
        if let Some(g) = &takeover_guidance {
            messages.push(json!({
                "role": "user",
                "content": format!("（用户接管并补充指示：{}）", g)
            }));
        }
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

