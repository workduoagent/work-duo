//! 智能体运行时 Tauri 命令入口（供前端 invoke）。
//!
//!  - `run_agent_task`：启动一轮任务（后台 spawn ReAct 循环，事件流推前端）；
//!  - `submit_approval_decision`：回传高危操作审批决策；
//!  - `cancel_agent_task`：取消当前任务（best-effort）。
//!
//! 命令经 `@tauri-apps/plugin-sql` 读取 agent_info 与关联表，组装 `AgentRuntimeConfig`，
//! 不依赖前端重复传参（前端仅传 agentId + prompt + workspace）。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};

use tauri::AppHandle;
use tauri::Manager;
use tauri::State;

use sqlx::Row;
use tauri_plugin_sql::{DbInstances, DbPool};
use serde_json;

/// 自测闭环 run_id 自增序号（与毫秒时间戳组合，保证单次进程内唯一且可读）。
static RUN_ID_SEQ: AtomicU64 = AtomicU64::new(0);

/// 生成自测运行 id（如 `run-1715223456789-0`）。
pub(crate) fn next_run_id() -> String {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seq = RUN_ID_SEQ.fetch_add(1, Ordering::SeqCst);
    format!("run-{ts}-{seq}")
}

/// 当前毫秒时间戳（用于运行记录）。
fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

use crate::agent::hitl::approval::ApprovalDecisionInput;
use crate::agent::events;
use crate::agent::hitl::recovery::RecoveryDecision;
use crate::agent::engine::runtime::AgentRuntime;
use crate::agent::engine::runtime::RunRecord;
use crate::agent::engine::tools::{PathGuard, ToolContext};
use crate::agent::types::BranchStep;
use crate::agent::types::PlanBranchGenerated;
use crate::agent::types::PlanDAG;
use crate::agent::types::ReadArtifactResult;
use crate::agent::knowledge::knowledge;
use crate::agent::knowledge::memory::{self, HeatmapPoint, MemoryItem};

/// 前端入参（run_agent_task）。
///
/// `Default` 是给 `resume_run` 用的：续跑只关心 plan_override / pre_completed /
/// initial_context 三样材料，其余"本轮临时启停"的开关一概沿用角色配置（None）。
#[derive(serde::Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct RunAgentTaskInput {
    pub agent_id: String,
    pub prompt: String,
    #[serde(default)]
    pub workspace: Option<String>,
    /// 前端建好的会话 id（agent_conversation_session.id），用于累计 input_token 与上下文压缩。
    #[serde(default)]
    pub session_id: Option<String>,
    /// 前端建好的本轮 id（agent_conversation_round.id），ReAct 循环结束后由 Rust 回填 raw_messages_json。
    #[serde(default)]
    pub round_id: Option<String>,
    /// 本轮临时禁用的技能 id 列表（仅会话内有效，不写库）。load_config 据此从技能工具集中剔除。
    #[serde(default)]
    pub disabled_skill_ids: Option<Vec<String>>,
    /// 本轮临时禁用的 MCP 服务 id 列表（仅会话内有效，不写库）。load_config 据此剔除该服务下全部工具。
    #[serde(default)]
    pub disabled_mcp_ids: Option<Vec<String>>,
    /// 本轮临时禁用的单个 MCP 工具 id 列表（仅会话内有效，不写库）。键为 mcp_tool_definition.id。
    #[serde(default)]
    pub disabled_mcp_tool_ids: Option<Vec<String>>,
    /// 本轮临时启用的技能 id 列表（`@` 提及触发，仅会话内有效，不写库）。
    /// 可包含「智能体未绑定」的技能——load_config 据此把其临时并入工具集（受 MAX_SKILLS 兜底）。
    #[serde(default)]
    pub enabled_skill_ids: Option<Vec<String>>,
    /// 本轮临时启用的 MCP 服务 id 列表（`@` 提及触发，仅会话内有效，不写库）。
    /// 可包含「智能体未绑定」的 MCP 服务——load_config 据此把其全部工具临时并入工具集。
    #[serde(default)]
    pub enabled_mcp_ids: Option<Vec<String>>,
    /// 本轮临时禁用的插件 id 列表（仅会话内有效，不写库）。load_config 据此从插件工具集中剔除。
    #[serde(default)]
    pub disabled_plugin_ids: Option<Vec<String>>,
    /// 本轮临时启用的插件 id 列表（`@` 提及触发，仅会话内有效，不写库）。
    /// 可包含「智能体未绑定」的插件——load_config 据此临时并入工具集（受 10 个上限兜底）。
    #[serde(default)]
    pub enabled_plugin_ids: Option<Vec<String>>,
    /// 本轮用户消息附件（多模态图片）。前端契约 { type, dataUrl, name? }。
    #[serde(default)]
    pub attachments: Option<Vec<crate::agent::types::AttachmentInput>>,
    /// §3.2 分支重跑：前端直接提供完整计划（head + 新分支 tail），跳过 LLM 规划阶段，
    /// 流水线仅执行 tail 新分支（head 由 `pre_completed` 标记为已完成、跳过执行）。
    #[serde(default)]
    pub plan_override: Option<PlanDAG>,
    /// 分支起点之前的已完成 head 步骤 task_id 列表（流水线跳过执行，仅沿用其结果）。
    #[serde(default)]
    pub pre_completed: Option<Vec<String>>,
    /// 产物管道初始上下文（head 步骤的已完成摘要），供 tail 步骤续接。
    #[serde(default)]
    pub initial_context: Option<String>,
    /// P2-2（2026-09-23）：期望产物清单（相对工作空间路径）。非空且绑定 workspace 时注入系统提示
    /// 做收尾核对（文件名逐字一致、缺一不可）——修复「做了 90% 的活但不落盘最终产物」。
    #[serde(default)]
    pub expected_artifacts: Option<Vec<String>>,
}

/// 启动一轮智能体任务。
/// 预算软窗口看门狗（P0-1 两阶段软超时，2026-09-23）：run 预算到期前 `RUN_SOFT_WINDOW` 先置位
/// 既有 `cancel_flag`——流水线在既有边界检查点停止发起新步骤、在途调用自然收尾（timeout 到点
/// 硬 drop 内层 future 无法「等收尾」，软阶段必须在到点前置位）。返回 JoinHandle 供 run 结束后
/// abort，防止取消信号泄漏到该 Agent 的下一个任务。预算 ≤ 软窗口时不启用（防 0 点即取消）。
fn spawn_budget_watchdog(
    cancel_flag: std::sync::Arc<AtomicBool>,
    fired: std::sync::Arc<AtomicBool>,
    run_limit: std::time::Duration,
) -> Option<tauri::async_runtime::JoinHandle<()>> {
    let soft = run_limit.saturating_sub(crate::agent::engine::runtime::RUN_SOFT_WINDOW);
    if soft.is_zero() {
        return None;
    }
    Some(tauri::async_runtime::spawn(async move {
        tokio::time::sleep(soft).await;
        fired.store(true, std::sync::atomic::Ordering::SeqCst);
        cancel_flag.store(true, std::sync::atomic::Ordering::SeqCst);
        tracing::warn!("[agent] run 预算软窗口触发：停止发起新步骤，等待在途调用收尾");
    }))
}

#[tauri::command]
pub async fn run_agent_task(
    app: AppHandle,
    runtime: State<'_, AgentRuntime>,
    input: RunAgentTaskInput,
) -> Result<(), String> {
    // 并发互斥（spawn 前主闸门，且必须早于 load_config）：连点「运行」时第二次请求
    // 立刻拿到 Err，零 DB 开销；若 load_config 失败，guard 随 `?` 提前 return 自动 Drop，
    // 锁正确释放，无需额外处理。
    // 20260919002：锁粒度 per-agent——同一 Agent 互斥，不同 Agent 可并行。
    let (task_state, running_guard) = match runtime.try_acquire_run_lock(&input.agent_id) {
        Some(pair) => pair,
        None => {
            tracing::warn!("[agent] run_agent_task: agent {} 已有任务在运行，拒绝重复启动", input.agent_id);
            return Err("该智能体已有任务正在运行，请先等待其完成或点击停止。".into());
        }
    };

    let cfg = load_config(
        &app,
        &input.agent_id,
        input.workspace.clone(),
        input.session_id.clone(),
        input.round_id.clone(),
        input.disabled_skill_ids.clone(),
        input.disabled_mcp_ids.clone(),
        input.disabled_mcp_tool_ids.clone(),
        input.enabled_skill_ids.clone(),
        input.enabled_mcp_ids.clone(),
        input.disabled_plugin_ids.clone(),
        input.enabled_plugin_ids.clone(),
        input.attachments.clone(),
        Some(input.prompt.clone()),
        input.expected_artifacts.clone(),
    )
    .await?;

    tracing::info!(
        "[agent] run_agent_task 收到请求: agent_id={} prompt_len={} workspace={:?} 附件数={}",
        input.agent_id,
        input.prompt.chars().count(),
        input.workspace,
        input.attachments.as_ref().map(|a| a.len()).unwrap_or(0),
    );

    let app_clone = app.clone();
    let rt = runtime.inner().clone();
    let prompt = input.prompt.clone();
    // §3.2 分支重跑：把前端传入的计划覆盖 / 预完成步骤 / 初始上下文透传给 run_task。
    let plan_override = input.plan_override.clone();
    let pre_completed: std::collections::HashSet<String> =
        input.pre_completed.clone().unwrap_or_default().into_iter().collect();
    let initial_context = input.initial_context.clone().unwrap_or_default();
    // #8 per-run：UI 入口也注入内部 run_id（不入 run_registry、前端不感知），保证并发 run 的轨迹桶隔离。
    let internal_rid = next_run_id();

    // 锁已在上方入口处抢占（running_guard）：跨 spawn 持有，run_task 任意出口
    // （正常 / 取消 / panic）自动复位 running 并回收状态束；本处不再抢锁。
    events::reset_trace(&internal_rid); // #8 per-run：重置该 run 的轨迹桶
    // 台账 D4：注入归属上下文——终态落盘（agent_run_trace）的轨迹行带 agent/session，
    // 历史回放可按会话/智能体检索（spawn 顶层同步调用，桶内可见）。
    events::set_trace_context(
        &internal_rid,
        Some(input.agent_id.clone()),
        input.session_id.clone(),
    );
    // M0 运行身份：起播即建档（旧行为是终态才落 agent_run_trace，卡住/崩掉的运行库里零记录）。
    // 放在 spawn 之前——连 spawn 都没起来的情况也要留下一行，否则"点了没反应"无从查起。
    crate::agent::run::open_run(
        &app,
        &crate::agent::run::OpenRun {
            run_id: &internal_rid,
            agent_id: &input.agent_id,
            session_id: input.session_id.as_deref(),
            round_id: input.round_id.as_deref(),
            // 前端这条入口不是续跑入口（续跑一律走 resume_run，见 check_run_resume 的核验）。
            resumed_from: None,
        },
        &cfg,
    )
    .await;
    // 把 run_id 告知前端：此前它是 Rust 私有量（"前端不感知"），运行面板无从按 run 归属取数。
    events::emit_run_started(
        &app,
        &events::RunStartedPayload {
            run_id: &internal_rid,
            agent_id: &input.agent_id,
            session_id: input.session_id.as_deref(),
            status: crate::agent::run::status::RUNNING,
        },
    );
    tauri::async_runtime::spawn(async move {
        let _running_guard = running_guard;
        // #8 per-run：当前任务的所有 emit 点经 task_local 落到 internal_rid 桶，并发 run 互不串台。
        let _scope = crate::agent::events::with_run_id_scope(internal_rid.clone(), async move {
            tracing::info!("[agent] run_agent_task 后台任务已 spawn，开始 run_task");
            // 支柱① 终态铁律：run 级总墙钟兜底（验收口径第③层）。
            // 两阶段软超时（2026-09-23 L2 评审修正）：预算到期前 RUN_SOFT_WINDOW 先置位既有
            // cancel_flag——流水线在既有边界检查点停止发起新步骤、在途调用自然收尾（timeout
            // 到点硬 drop 内层 future 无法「等收尾」）；watchdog 在 run 结束后 abort，
            // 防止取消信号泄漏到该 Agent 的下一个任务。
            let run_limit = crate::agent::engine::runtime::run_wall_clock_limit();
            let cfg_workspace = cfg.workspace.clone();
            let budget_soft = std::sync::Arc::new(AtomicBool::new(false));
            // F014：task_state 以 Arc 共享——内层 spawn 任务与外层收尾检查各持一份。
            let ts_shared = std::sync::Arc::new(task_state);
            let watchdog = spawn_budget_watchdog(
                ts_shared.cancel_flag.clone(),
                budget_soft.clone(),
                run_limit,
            );
            // cfg 被 run_task 消耗，先捕获 run id 供 host_grant 清理（与 gate/审批写入同源）。
            // T5-c（修 P3）：这里必须是**真** run id——`tool_round` 写 grant 用的就是它，
            // 清理键与写入键同源才清得掉。此前用 `cfg.round_id`，于是没有 roundId 的
            // 运行（MCP 直驱）既清不掉、又能被别的运行跨任务命中同一空键。
            let host_run_id = internal_rid.clone();
            // F014：run_task 包进独立 spawn 任务 + JoinError 检查——任务内 panic 原本会
            // 击穿本 spawn 块（finalize/emit/end_time 全跳过，前端整轮"进行中"直到重启），
            // 现把 panic 转成正常错误走既有非正常终态收尾路径。
            let mut run_handle = {
                let rt2 = rt.clone();
                let app2 = app_clone.clone();
                let ts_inner = ts_shared.clone();
                // run_id 作用域必须在**这个新任务**里重新注入：task_local 不跨 tokio::spawn 继承。
                // F014 把 run_task 包进独立 spawn 做 panic 隔离时漏了这一步，后果是 #8 的 per-run
                // 轨迹桶与 F007 的事件归属戳一起失效——实测轨迹全落 "" 桶、agent_get_run_trace
                // 恒空、并发 run 串台、运行台账取不到 token（2026-12-02 M0 自测抓出）。
                let rid_for_task = internal_rid.clone();
                tokio::spawn(crate::agent::events::with_run_id_scope(
                    rid_for_task,
                    async move {
                        rt2.run_task(&app2, cfg, prompt, plan_override, pre_completed, initial_context, &ts_inner).await
                    },
                ))
            };
            // 终态原因随错误一起带出——不从错误文本里反推原因码（关键词判据正是本期要治的病）。
            let run_outcome: Result<(), (&'static str, String)> = match tokio::time::timeout(run_limit, &mut run_handle).await {
                Ok(Ok(())) => Ok(()),
                Ok(Err(join)) => Err((
                    crate::agent::run::reason::PANIC,
                    format!("运行内部异常退出（panic）：{join}"),
                )),
                Err(_) => {
                    // 保持既有硬超时语义：到点显式 abort 内层任务（若放弃 handle，任务会脱管续跑）。
                    run_handle.abort();
                    Err((
                        crate::agent::run::reason::RUN_BUDGET_EXHAUSTED,
                        format!("运行总时长超时（{}s），已强制终止", run_limit.as_secs()),
                    ))
                }
            };
            if let Some(h) = watchdog {
                let _ = h.abort();
            }
            // 服务器托管（Host）：run 结束强制过期该 run 的全部 host_grant（设计稿 §7.2，
            // 「记住」仅限本任务内——正常/取消/超时任意出口都清理，跨 run 本就不互认）。
            // T5-c：清理键换成真 run id 后这里恒非空，保留判空只为兜住"没进过 spawn 作用域"的异常。
            if !host_run_id.is_empty() {
                crate::host::authz::cleanup_run_grants(&app_clone, &host_run_id).await;
            }
            match &run_outcome {
                Ok(()) => {}
                Err((_code, reason)) => {
                    tracing::warn!(
                        "[agent] run_agent_task: run 非正常退出（{reason}）——强制终态，释放运行锁"
                    );
                    // P0-2：非正常终态 reply 必须非空（原因 + 已产出文件表）。
                    crate::agent::events::finalize_run_summary(
                        cfg_workspace.as_deref(),
                        "run_budget_exhausted",
                        &reason,
                    );
                    crate::agent::events::emit_task_error(&app_clone, &reason);
                }
            }
            // P0-2：软收尾（预算提前结束）/ 用户取消同样写观测兜底（reply 非空）。
            if run_outcome.is_ok() {
                if ts_shared.cancel_requested.load(Ordering::SeqCst) {
                    crate::agent::events::finalize_run_summary(
                        cfg_workspace.as_deref(),
                        "cancelled_by_user",
                        "任务已被用户取消；已产出文件保留，可据此续跑",
                    );
                } else if budget_soft.load(Ordering::SeqCst) {
                    tracing::warn!("[agent] run_agent_task: 预算软窗口生效，任务提前收尾");
                    crate::agent::events::finalize_run_summary(
                        cfg_workspace.as_deref(),
                        "run_budget_exhausted",
                        "运行预算耗尽（软收尾），已停止发起新步骤",
                    );
                    crate::agent::events::emit_task_error(
                        &app_clone,
                        "运行预算耗尽，已保留已产出文件；可加大 WD_RUN_MAX_SECS 或拆分任务后续跑",
                    );
                }
            }
            // M0 运行身份：写终态（判据与 run_task_ex 共用 run::decide_terminal，避免两处漂移）。
            {
                let (st, rs, err_text) = crate::agent::run::decide_terminal(
                    ts_shared.cancel_requested.load(Ordering::SeqCst),
                    &run_outcome,
                    budget_soft.load(Ordering::SeqCst),
                    crate::agent::events::run_trace_error(&internal_rid),
                    &crate::agent::events::run_degraded(&internal_rid),
                    crate::agent::events::run_health_failed(&internal_rid),
                    crate::agent::events::run_zero_change(&internal_rid),
                );
                crate::agent::run::finalize_run(
                    &app_clone,
                    &internal_rid,
                    st,
                    rs,
                    err_text.as_deref(),
                )
                .await;
            }
            tracing::info!("[agent] run_agent_task 后台任务 run_task 结束");
        })
        .await;
    });
    Ok(())
}

/// 自测闭环专用：启动一轮任务并返回 `run_id`，供 `get_status`/`wait_task` 轮询。
///
/// 内部**完全复用** `run_agent_task` 的既有链路（全局互斥锁 → `load_config` → spawn `run_task`），
/// 仅额外在 `AgentRuntime::run_registry` 中写入一条 `running` 记录，并在 run_task 结束后置为 `done`。
/// 不改变 `run_agent_task` 的任何既有行为（其 run_id 为 None，不入表），零侵入。
#[tauri::command]
pub async fn run_task_ex(
    app: AppHandle,
    runtime: State<'_, AgentRuntime>,
    input: RunAgentTaskInput,
) -> Result<String, String> {
    run_task_ex_with_origin(app, runtime.inner().clone(), input, None).await
}

/// `run_task_ex` 的实现内核（T5-c 抽出）。
///
/// 唯一多出来的入参是 `resumed_from`：续跑要在台账行上写下"这次是接着哪一次跑的"，
/// 而它**不能**做成 `RunAgentTaskInput` 的字段——那是前端与 MCP 都能直接填的入参，
/// 谁来都能声称"我接着那条跑"，台账就不作数了。只有 `resume_run` 这条经过
/// 状态核验（见 `check_run_resume`）的路径才写得到它。
/// 这也正是本批刻意不给 `agent_run` 加"续跑次数"之类派生列的原因：能由入参写出来的
/// 事实不是事实。
pub(crate) async fn run_task_ex_with_origin(
    app: AppHandle,
    runtime: AgentRuntime,
    input: RunAgentTaskInput,
    resumed_from: Option<&str>,
) -> Result<String, String> {
    let run_id = next_run_id();

    // 20260919002：锁粒度 per-agent——同一 Agent 互斥，不同 Agent 可并行。
    let (task_state, running_guard) = match runtime.try_acquire_run_lock(&input.agent_id) {
        Some(pair) => pair,
        None => {
            return Err(format!(
                "智能体 {} 已有任务正在运行，请先等待其完成。",
                input.agent_id
            ));
        }
    };

    let cfg = load_config(
        &app,
        &input.agent_id,
        input.workspace.clone(),
        input.session_id.clone(),
        input.round_id.clone(),
        input.disabled_skill_ids.clone(),
        input.disabled_mcp_ids.clone(),
        input.disabled_mcp_tool_ids.clone(),
        input.enabled_skill_ids.clone(),
        input.enabled_mcp_ids.clone(),
        input.disabled_plugin_ids.clone(),
        input.enabled_plugin_ids.clone(),
        input.attachments.clone(),
        Some(input.prompt.clone()),
        input.expected_artifacts.clone(),
    )
    .await?;

    {
        let mut reg = runtime.run_registry.lock().await;
        reg.insert(
            run_id.clone(),
            RunRecord {
                run_id: run_id.clone(),
                agent_id: input.agent_id.clone(),
                session_id: input.session_id.clone(),
                round_id: input.round_id.clone(),
                status: "running".to_string(),
                ledger_status: None,
                ended_reason: None,
                started_at: now_ms(),
                finished_at: None,
                error: None,
            },
        );
    }

    let app_clone = app.clone();
    let rt = runtime.clone();
    let prompt = input.prompt.clone();
    let plan_override = input.plan_override.clone();
    let pre_completed: std::collections::HashSet<String> =
        input.pre_completed.clone().unwrap_or_default().into_iter().collect();
    let initial_context = input.initial_context.clone().unwrap_or_default();
    let reg = runtime.run_registry.clone();
    let rid = run_id.clone();
    // 运行台账专用副本：内层 async move 需要按 move 取 run_id，而外层收尾还要用 `rid`
    // 更新 run_registry，故给内层单独一份，避免"borrow of moved value"。
    let rid_ledger = rid.clone();

    events::reset_trace(&rid); // #8 per-run：重置该 run 的轨迹桶
    // 台账 D4：同上——归属上下文注入（run_task_ex / MCP 链路）。
    events::set_trace_context(&rid, Some(cfg.agent_id.clone()), cfg.session_id.clone());
    // M0 运行身份：MCP / 外部驱动链路同样起播建档（两条入口共用一张表，
    // 否则外部驱动的 run 在运行列表里是隐形的——通道不对等就是这么来的）。
    crate::agent::run::open_run(
        &app,
        &crate::agent::run::OpenRun {
            run_id: &rid,
            agent_id: &cfg.agent_id,
            session_id: cfg.session_id.as_deref(),
            round_id: cfg.round_id.as_deref(),
            // v51（T5-c）：只有 resume_run 会带进来，普通运行恒 None。
            resumed_from,
        },
        &cfg,
    )
    .await;
    events::emit_run_started(
        &app,
        &events::RunStartedPayload {
            run_id: &rid,
            agent_id: &cfg.agent_id,
            session_id: cfg.session_id.as_deref(),
            status: crate::agent::run::status::RUNNING,
        },
    );
    // 超时/取消/预算标志（P0-1+P1-2，2026-09-23）：registry 终态区分 done / error / cancelled，
    // 且非正常终态必须带结构化 error（否则观测上分不清「正常完成/被终止/被取消」，违反支柱③）。
    let timed_out = std::sync::Arc::new(AtomicBool::new(false));
    let to_flag = timed_out.clone();
    let budget_soft = std::sync::Arc::new(AtomicBool::new(false));
    let budget_out = budget_soft.clone();
    let cancel_in = task_state.cancel_requested.clone();
    let cancel_out = cancel_in.clone();
    let cfg_workspace = cfg.workspace.clone();
    tauri::async_runtime::spawn(async move {
        let _running_guard = running_guard;
        // #8 per-run：当前任务的所有 emit 点经 task_local 落到 rid 桶，并发 run 互不串台。
        let _scope = crate::agent::events::with_run_id_scope(rid.clone(), async move {
            // 支柱① 终态铁律：run 级总墙钟兜底（同 run_agent_task，含预算软窗口两阶段收尾）。
            let run_limit = crate::agent::engine::runtime::run_wall_clock_limit();
            // F014：task_state 以 Arc 共享——内层 spawn 任务与外层收尾检查各持一份。
            let ts_shared = std::sync::Arc::new(task_state);
            let watchdog = spawn_budget_watchdog(
                ts_shared.cancel_flag.clone(),
                budget_soft.clone(),
                run_limit,
            );
            // F014：run_task 包进独立 spawn 任务 + JoinError 检查（同 run_agent_task，
            // panic 转正常错误走非正常终态收尾，不再击穿 finalize/emit/end_time 写入）。
            let mut run_handle = {
                let rt2 = rt.clone();
                let app2 = app_clone.clone();
                let ts_inner = ts_shared.clone();
                // 同 run_agent_task：task_local 不跨 tokio::spawn，需在新任务顶层重注作用域，
                // 否则 #8 per-run 轨迹桶与 F007 事件归属戳双双失效。
                let rid_for_task = rid_ledger.clone();
                tokio::spawn(crate::agent::events::with_run_id_scope(
                    rid_for_task,
                    async move {
                        rt2.run_task(
                            &app2,
                            cfg,
                            prompt,
                            plan_override,
                            pre_completed,
                            initial_context,
                            &ts_inner,
                        )
                        .await
                    },
                ))
            };
            // 终态原因随错误一起带出（同 run_agent_task，不从错误文本反推原因码）。
            let run_outcome: Result<(), (&'static str, String)> = match tokio::time::timeout(run_limit, &mut run_handle).await {
                Ok(Ok(())) => Ok(()),
                Ok(Err(join)) => Err((
                    crate::agent::run::reason::PANIC,
                    format!("运行内部异常退出（panic）：{join}"),
                )),
                Err(_) => {
                    // 保持既有硬超时语义：到点显式 abort 内层任务（若放弃 handle，任务会脱管续跑）。
                    run_handle.abort();
                    Err((
                        crate::agent::run::reason::RUN_BUDGET_EXHAUSTED,
                        format!("运行总时长超时（{}s），已强制终止", run_limit.as_secs()),
                    ))
                }
            };
            if let Some(h) = watchdog {
                let _ = h.abort();
            }
            // T5-c（同类落点补全）：run 结束清理 host_grant 这件事此前**只有 `run_agent_task`
            // 那条入口做了**，MCP 直驱的 `run_task_ex` 从来没清过——而"外部编程工具把 WorkDuo
            // 当产品驱动"正是 MCP 链路。承诺（"run 结束强制过期该 run 的全部 host_grant"）写在
            // run_agent_task 的注释里，却只对前端入口成立。两条入口现在共用同一段收尾。
            if !rid_ledger.is_empty() {
                crate::host::authz::cleanup_run_grants(&app_clone, &rid_ledger).await;
            }
            match &run_outcome {
                Ok(()) => {}
                Err((_code, reason)) => {
                    to_flag.store(true, Ordering::Relaxed);
                    tracing::warn!(
                        "[agent] run_task_ex: run 非正常退出（{reason}）——强制终态，释放运行锁"
                    );
                    // P0-2：非正常终态 reply 必须非空（原因 + 已产出文件表）。
                    crate::agent::events::finalize_run_summary(
                        cfg_workspace.as_deref(),
                        "run_budget_exhausted",
                        &reason,
                    );
                    crate::agent::events::emit_task_error(&app_clone, &reason);
                }
            }
            // P0-2：软收尾（预算提前结束）/ 用户取消同样写观测兜底（reply 非空）。
            if run_outcome.is_ok() {
                if cancel_in.load(Ordering::SeqCst) {
                    crate::agent::events::finalize_run_summary(
                        cfg_workspace.as_deref(),
                        "cancelled_by_user",
                        "任务已被用户取消；已产出文件保留，可据此续跑",
                    );
                } else if budget_soft.load(Ordering::SeqCst) {
                    tracing::warn!("[agent] run_task_ex: 预算软窗口生效，任务提前收尾");
                    crate::agent::events::finalize_run_summary(
                        cfg_workspace.as_deref(),
                        "run_budget_exhausted",
                        "运行预算耗尽（软收尾），已停止发起新步骤",
                    );
                    crate::agent::events::emit_task_error(
                        &app_clone,
                        "运行预算耗尽，已保留已产出文件；可加大 WD_RUN_MAX_SECS 或拆分任务后续跑",
                    );
                }
            }
            // M0 运行身份：写终态（判据与 run_agent_task 共用 run::decide_terminal）。
            {
                let (st, rs, err_text) = crate::agent::run::decide_terminal(
                    cancel_in.load(Ordering::SeqCst),
                    &run_outcome,
                    budget_soft.load(Ordering::SeqCst),
                    crate::agent::events::run_trace_error(&rid_ledger),
                    &crate::agent::events::run_degraded(&rid_ledger),
                    crate::agent::events::run_health_failed(&rid_ledger),
                    crate::agent::events::run_zero_change(&rid_ledger),
                );
                crate::agent::run::finalize_run(&app_clone, &rid_ledger, st, rs, err_text.as_deref()).await;
            }
        })
        .await;
        let mut reg = reg.lock().await;
        if let Some(rec) = reg.get_mut(&rid) {
            // 终态三态（P1-2）：error=超时/预算耗尽；cancelled=用户取消；done=正常完成。
            // P0-2：非正常终态 rec.error 必须带结构化原因（MCP get_status 可读）。
            if timed_out.load(Ordering::Relaxed) || budget_out.load(Ordering::Relaxed) {
                rec.status = "error".to_string();
                rec.error = Some("run_budget_exhausted".to_string());
            } else if cancel_out.load(Ordering::SeqCst) {
                rec.status = "cancelled".to_string();
                rec.error = Some("cancelled_by_user".to_string());
            } else {
                rec.status = "done".to_string();
            }
            rec.finished_at = Some(now_ms());
        }
    });

    Ok(run_id)
}

/* ======================== T5-c 断点续跑（方案附录 E.2 第 2/3/4 步） ======================== */

/// 「这次中断为什么续不了」的原因码。界面按它出文案，不在前端再猜一遍判据——
/// 与 `run::status` / `run::reason` 同一纪律：词汇只在这一处定义（`fb9a91c` 的教训）。
pub mod resume_block {
    /// 台账里没有这条 run（建档失败，或 run_id 写错）。
    pub const NO_RUN: &str = "no_run";
    /// 角色档案已经不在了：续跑要重新装配运行配置，没角色就没法跑。
    pub const NO_AGENT: &str = "no_agent";
    /// 那次运行是跑完的（succeeded / partial / failed）——没有"断点"可接。
    pub const NOT_INTERRUPTED: &str = "not_interrupted";
    /// 还在跑，或正等人点头：那是"当前"，不是"断点"（E.3 明确不做跨进程接管在跑的运行）。
    pub const STILL_ACTIVE: &str = "still_active";
    /// 自由会话没有 session_id：图里的节点无从定位。
    pub const NO_SESSION: &str = "no_session";
    /// 没有工作目录：实体图落在 `<workspace>/.wd_mem/graph/`，没目录就没图。
    pub const NO_WORKSPACE: &str = "no_workspace";
    /// 图打不开（目录被删 / 换机器 / 工作空间已移走）。
    pub const NO_GRAPH: &str = "no_graph";
    /// 图里没有属于这次运行的未作废节点：要么从没进过规划，
    /// 要么已被同会话后来的任务置 obsolete（P5 的销毁性）。
    pub const NO_PLAN: &str = "no_plan";
    /// 每一步都已闭环：剩下的是收尾，不是续跑。
    pub const ALREADY_DONE: &str = "already_done";
    /// 已经有一次运行接过它（带着那次的 run_id，界面指过去，而不是再开一条）。
    pub const ALREADY_RESUMED: &str = "already_resumed";

    /// 全部取值（机检拿它对账，防"加了档但界面漏配文案"——与 ended_reason 那张词表同法）。
    pub const ALL: &[&str] = &[
        NO_RUN,
        NO_AGENT,
        NOT_INTERRUPTED,
        STILL_ACTIVE,
        NO_SESSION,
        NO_WORKSPACE,
        NO_GRAPH,
        NO_PLAN,
        ALREADY_DONE,
        ALREADY_RESUMED,
    ];
}

/// 一次中断运行的可续性判定（运行记录页与 MCP 共用同一份，不各写一套）。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunResumeCheck {
    pub run_id: String,
    pub resumable: bool,
    /// 不可续的原因码（`resumable=true` 时为 None）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked_by: Option<&'static str>,
    /// 人读的那一句原因（界面直接显示，不再拼）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked_detail: Option<String>,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_reason: Option<String>,
    /// 这次运行的步骤总数 / 已闭环数 / 还没跑的步骤标题。
    pub total_steps: usize,
    pub done_steps: usize,
    pub pending_titles: Vec<String>,
    /// 已经接过它的那次运行（ALREADY_RESUMED 时给出）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resumed_by: Option<String>,
}

/// 台账行 + 恢复材料 + 原任务文本，一次读齐。
///
/// `check_run_resume` 与 `resume_run` 共用它，而不是各读一遍：判的时候说"能续"、
/// 跑的时候读不到材料，是两个答案并存的另一种形态（本批要治的就是这一类）。
async fn prepare_resume(
    app: &AppHandle,
    run_id: &str,
) -> Result<(RunResumeCheck, Option<crate::agent::engine::graph::ResumeSource>, String), String> {
    use crate::agent::run::status as st;
    let pool = crate::agent::engine::round_compactor::get_pool(app).await?;
    let row = sqlx::query(
        "SELECT status, ended_reason, agent_id, session_id, round_id, workspace \
         FROM agent_run WHERE run_id = ?",
    )
    .bind(run_id)
    .fetch_optional(&pool)
    .await
    .map_err(|e| format!("读运行台账失败：{e}"))?;

    // 不可续的每一种都要给出"为什么"和"那怎么办"，而不只是一个灰按钮
    // （沿用 T3-a「无快照就写文字不写灰按钮」那条口径）。
    let no = |blocked: &'static str,
             detail: String,
             status: String,
             ended: Option<String>,
             resumed_by: Option<String>,
             steps: (usize, usize, Vec<String>)| {
        (
            RunResumeCheck {
                run_id: run_id.to_string(),
                resumable: false,
                blocked_by: Some(blocked),
                blocked_detail: Some(detail),
                status,
                ended_reason: ended,
                total_steps: steps.0,
                done_steps: steps.1,
                pending_titles: steps.2,
                resumed_by,
            },
            None,
            String::new(),
        )
    };

    let Some(row) = row else {
        return Ok(no(
            resume_block::NO_RUN,
            "台账里查不到这次运行（可能是起播建档时数据库不可用，或 run_id 写错）。".to_string(),
            String::new(),
            None,
            None,
            (0, 0, Vec::new()),
        ));
    };
    let status: String = row.try_get("status").unwrap_or_default();
    let ended: Option<String> = row.try_get("ended_reason").ok().flatten();
    let agent_id: String = row.try_get("agent_id").unwrap_or_default();
    let session_id: Option<String> = row.try_get("session_id").ok().flatten();
    let round_id: Option<String> = row.try_get("round_id").ok().flatten();
    let workspace: Option<String> = row.try_get("workspace").ok().flatten();
    let resumed_by: Option<String> = sqlx::query_scalar(
        "SELECT run_id FROM agent_run WHERE resumed_from = ? ORDER BY started_at DESC LIMIT 1",
    )
    .bind(run_id)
    .fetch_optional(&pool)
    .await
    .ok()
    .flatten();

    // 已经续跑过一次就不给第二次：重复续跑会开出两条平行分支，台账说不清哪条是正身。
    if let Some(newer) = &resumed_by {
        return Ok(no(
            resume_block::ALREADY_RESUMED,
            format!("这次运行已经由 {newer} 接过一次了。要看进展就去看那条，别在这条上再开一份。"),
            status,
            ended,
            resumed_by.clone(),
            (0, 0, Vec::new()),
        ));
    }
    if status == st::RUNNING || status == st::AWAITING_DECISION {
        return Ok(no(
            resume_block::STILL_ACTIVE,
            "这次运行还没结束（正在跑，或正等人点头）——续跑接的是已经断掉的运行，不抢当前这条。".to_string(),
            status,
            ended,
            resumed_by,
            (0, 0, Vec::new()),
        ));
    }
    // 「跑完但打折」(partial) 与「跑完但失败」(failed) 都不算断点：步骤都走完了，
    // 剩下的是重做而不是接着做。这条要说白，否则用户以为按钮坏了。
    if status != st::BLOCKED && status != st::CANCELLED {
        return Ok(no(
            resume_block::NOT_INTERRUPTED,
            format!("这次运行的终态是 {status}：步骤已经全部走完，没有中断点可接。要换个做法请重新发一次任务。"),
            status,
            ended,
            resumed_by,
            (0, 0, Vec::new()),
        ));
    }
    let agent_alive: Option<i64> = sqlx::query_scalar("SELECT COUNT(*) FROM agent_info WHERE id = ?")
        .bind(&agent_id)
        .fetch_optional(&pool)
        .await
        .ok()
        .flatten();
    if agent_id.trim().is_empty() || agent_alive.unwrap_or(0) == 0 {
        return Ok(no(
            resume_block::NO_AGENT,
            "这个角色已经删除或没记进台账——续跑要重新装配的运行配置（模型、权限档、绑定的技能与工具）已经不存在。".to_string(),
            status,
            ended,
            resumed_by,
            (0, 0, Vec::new()),
        ));
    }
    let Some(sid) = session_id.filter(|s| !s.trim().is_empty()) else {
        return Ok(no(
            resume_block::NO_SESSION,
            "这次运行没有会话归属（自由会话那条通道不建会话），实体图里的节点无从定位。".to_string(),
            status,
            ended,
            resumed_by,
            (0, 0, Vec::new()),
        ));
    };
    let Some(ws) = workspace.filter(|w| !w.trim().is_empty()) else {
        return Ok(no(
            resume_block::NO_WORKSPACE,
            "这次运行没绑定工作目录，而计划与每步状态就落在那个工作目录的实体图里（.wd_mem/graph/）。".to_string(),
            status,
            ended,
            resumed_by,
            (0, 0, Vec::new()),
        ));
    };
    let graph = match crate::agent::engine::graph::KnowledgeGraph::open(Some(&ws)) {
        Ok(g) => g,
        Err(e) => {
            return Ok(no(
                resume_block::NO_GRAPH,
                format!("打不开这份工作空间的实体图：{e}"),
                status,
                ended,
                resumed_by,
                (0, 0, Vec::new()),
            ))
        }
    };
    let Some(mut src) = graph.resume_source(&sid, run_id) else {
        // 图里没有这份计划了。说清是哪一种：被后来的任务作废，还是从没规划过。
        let still_there: bool = graph
            .session_tasks(&sid)
            .iter()
            .any(|n| n.props.get("status").and_then(|v| v.as_str()) != Some("obsolete"));
        return Ok(no(
            resume_block::NO_PLAN,
            if still_there {
                "图里那份计划属于同会话的**另一次**运行（这次运行的那份已经被后来的任务作废）。".to_string()
            } else {
                "这份工作目录的实体图里没有这次运行留下的计划——它可能在别的机器上跑的，或 .wd_mem 被清过。".to_string()
            },
            status,
            ended,
            resumed_by,
            (0, 0, Vec::new()),
        ));
    };
    if src.legacy {
        // v51 之前写入的节点没有 runId，`resume_source` 退回按会话取。
        // 那就必须确认这次运行确实是该会话最新的一次，否则会把后来那次的计划当成它的。
        let latest: Option<String> = sqlx::query_scalar(
            "SELECT run_id FROM agent_run WHERE session_id = ? ORDER BY started_at DESC LIMIT 1",
        )
        .bind(&sid)
        .fetch_optional(&pool)
        .await
        .ok()
        .flatten();
        if latest.as_deref() != Some(run_id) {
            return Ok(no(
                resume_block::NO_PLAN,
                "这次运行的计划早于断点续跑功能，无法确认图里那份计划是不是它的——只认「该会话最新一次运行」的那份。".to_string(),
                status,
                ended,
                resumed_by,
                (0, 0, Vec::new()),
            ));
        }
    }
    src.pre_completed.retain(|t| src.plan.tasks.iter().any(|x| &x.task_id == t));
    let pending_titles: Vec<String> = src
        .plan
        .tasks
        .iter()
        .filter(|t| !src.pre_completed.contains(&t.task_id))
        .map(|t| t.title.clone())
        .collect();
    let steps = (src.total_steps, src.pre_completed.len(), pending_titles.clone());
    if pending_titles.is_empty() {
        return Ok(no(
            resume_block::ALREADY_DONE,
            format!("这次运行的 {} 个步骤都已闭环，没有要接着做的了。", src.total_steps),
            status,
            ended,
            resumed_by,
            steps,
        ));
    }
    // 原任务文本：优先轮次里的用户问题，退回图上的目标摘要。
    let mut base = String::new();
    if let Some(rid) = round_id.filter(|s| !s.trim().is_empty()) {
        base = sqlx::query_scalar("SELECT user_question FROM agent_conversation_round WHERE id = ?")
            .bind(&rid)
            .fetch_optional(&pool)
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
    }
    if base.trim().is_empty() {
        base = src.plan.goal_summary.clone();
    }
    // 点名"这是续跑"：不说，模型会把整份计划当新任务、连已闭环那几步一起重做一遍。
    let prompt = format!("{base}\n\n（这是一次断点续跑：先前那次运行中断了。已闭环的步骤见下，别重做；从未完成的步骤接着干。）");
    Ok((
        RunResumeCheck {
            run_id: run_id.to_string(),
            resumable: true,
            blocked_by: None,
            blocked_detail: None,
            status,
            ended_reason: ended,
            total_steps: steps.0,
            done_steps: steps.1,
            pending_titles: steps.2,
            resumed_by: None,
        },
        Some(src),
        prompt,
    ))
}

/// 判定一条中断运行能不能从断点继续（运行记录页据此决定给不给按钮、说什么原因）。
#[tauri::command]
pub async fn check_run_resume(app: AppHandle, run_id: String) -> Result<RunResumeCheck, String> {
    let (chk, _, _) = prepare_resume(&app, &run_id).await?;
    Ok(chk)
}

/// 从断点继续一次中断的运行（T5-c）。返回**新的** run_id（E.4 #1：续跑算新一次运行）。
///
/// 移植的是小分队 `resume_squad_session` 的形状，不是新造第三套：
///  - 拒绝重入 → 由 `run_task_ex_with_origin` 里的 per-agent 运行锁承接；
///  - 从持久事实恢复 → 这里从**实体图**读计划与每步状态（图 JSONL 一直增量落盘，
///    所以本批零新表零检查点列，见方案 E.3）；
///  - done 节点跳过 → `pre_completed` 交给流水线，已闭环那几步不重跑；
///  - 重写 owner_pid 防再被收割 → 这一条与小分队**不同**，理由写清楚：那边复用同一行
///    会话记录，不 rewrite 就会被下次启动清扫再收一遍；这边续跑是新 run_id 新行，
///    `open_run` 建档时就带本进程 PID，天然不会被误伤。刻意保留差异而不是照抄，
///    是因为台账多了一列 `resumed_from`——"谁接着跑的"这件事本身变成可查的了。
///
/// 🔴 绕开 P5（`plan_to_graph` 是销毁性的）：恢复源在**开新运行之前**一次读干净
/// （`prepare_resume` 返回 `ResumeSource` 快照）。新运行起来后确实会再写一遍图，
/// 但它用的是刚读出来的那份快照，不会回头去读已被置 obsolete 的节点。
#[tauri::command]
pub async fn resume_run(
    app: AppHandle,
    runtime: State<'_, AgentRuntime>,
    run_id: String,
) -> Result<String, String> {
    let (chk, src, prompt) = prepare_resume(&app, &run_id).await?;
    let Some(src) = src else {
        return Err(format!(
            "这次运行不能从断点继续：{}",
            chk.blocked_detail.unwrap_or_else(|| "原因未知".to_string())
        ));
    };
    let pool = crate::agent::engine::round_compactor::get_pool(&app).await?;
    let row = sqlx::query("SELECT agent_id, session_id, workspace FROM agent_run WHERE run_id = ?")
        .bind(&run_id)
        .fetch_optional(&pool)
        .await
        .map_err(|e| format!("读运行归属失败：{e}"))?
        .ok_or_else(|| "判定之后台账行消失了（数据库被外部改动？）".to_string())?;
    let input = RunAgentTaskInput {
        agent_id: row.try_get("agent_id").unwrap_or_default(),
        prompt,
        workspace: row.try_get("workspace").ok().flatten(),
        session_id: row.try_get("session_id").ok().flatten(),
        // 续跑**不复用**上一轮的 round_id：那一轮的转录已经封在库里（含 T5-a 回填那份
        // 中止说明），再往同一行写会把"上次断在哪儿"抹掉，续跑也就无从对照。
        // 没有 round_id 的运行不进会话正文（`run_task` 里"无 round_id，跳过回填"那条分支），
        // 材料进运行档案——这正是运行记录页这条入口该有的归属。
        round_id: None,
        plan_override: Some(src.plan),
        pre_completed: Some(src.pre_completed),
        initial_context: Some(src.initial_context),
        ..Default::default()
    };
    let new_run = run_task_ex_with_origin(app, runtime.inner().clone(), input, Some(&run_id)).await?;
    tracing::info!(
        "[agent] resume_run: 从 {run_id} 续跑为 {new_run}（已闭环 {} 步、待跑 {} 步）",
        chk.done_steps,
        chk.pending_titles.len()
    );
    Ok(new_run)
}

/// MCP 状态详情：在 `RunRecord` 基础上叠加「审批挂起」可观测性，供外部 Agent
/// 判断是否需要调 `agent_submit_approval` / `agent_submit_plan_decision`。
///
/// - `waiting_approval=true` 且 `pending` 非空：任务正卡在人工审批（高危工具或计划门禁）。
/// - 仅当 `status=running` 时才探测 Hub（done/error 后 Hub 已被流水线清空）。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentStatusDetail {
    /// 运行态。**一律报台账词汇**：`running` | `awaiting_decision` | `succeeded` | `partial`
    /// | `blocked` | `error` | `cancelled`（台账没落上时退回内存三态 `done`/`error`/`cancelled`）。
    ///
    /// 以前这里只报内存三态粗化副本，于是"有步骤被跳过、没干完"的运行会被报成 `done`。
    /// `awaiting_decision` 是 T5-a 起的**半终态**（卡片正等人点头，`is_terminal_status` 不认它），
    /// 别拿它当"还在干活"，也别拿它当结束。
    /// 判终态请用 `is_terminal_status`，别自己比字符串。
    pub status: String,
    /// 台账 `agent_run.ended_reason`（`done` | `completed_with_skips` | `orphaned`
    /// | `orphaned_awaiting` | …）。
    /// 与 `status` 配套：`partial` + `completed_with_skips` 才是"干了一部分"的完整说法。
    /// `orphaned` 与 `orphaned_awaiting` 的差别是被杀时**在干活还是在等人点头**（T5-a）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_reason: Option<String>,
    pub run_id: String,
    pub agent_id: String,
    /// 是否正等待人工审批（高危工具 / 计划门禁）。
    pub waiting_approval: bool,
    /// 是否正等待步骤级恢复决策（子任务失败重试耗尽；决策经 agent_submit_recovery_decision）。
    /// 20260922：此前恢复等待对 MCP 完全不可观测，外部驱动遇失败步骤即永久卡死。
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub recovery_waiting: bool,
    /// 挂起的审批摘要：`{kind:"tool", request:ApprovalRequest}` / `{kind:"plan", goal, stepCount}`
    /// 或 `{kind:"recovery", request:RecoveryRequest}`。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending: Option<serde_json::Value>,
    /// `wait_task_interactive` 因审批挂起提前返回时为 true（外部 Agent 应去 submit 而非空转）。
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub interrupted: bool,
    /// 台账 `agent_run.error`（降级原因串）。与 `partial` + `completed_with_skips` 配对，
    /// 驱动方据此知道"打折在哪一步"，不用再去翻日志。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// 这条状态是从哪儿读出来的：`memory`（run_registry，含挂起门禁现场）或
    /// `ledger`（`agent_run` 表回读，**没有** pending/waitingApproval——那三样只活在内存里，
    /// App 重启后就没有了）。声明射程，免得驱动方把"查不到挂起"读成"没有挂起"。
    pub source: &'static str,
}

/// 探测某智能体当前任务的人工门禁挂起（tool 审批 / plan 门禁 / recovery 恢复）。
///
/// 工作台控制塔与 `build_status_detail` 共用的单一事实源；返回的 JSON 携带
/// `kind` 字段供前端区分门禁类型。无挂起返回 `None`。
async fn probe_run_pending(runtime: &AgentRuntime, agent_id: &str) -> Option<serde_json::Value> {
    let task = runtime.resolve_task_state(Some(agent_id)).ok()?;
    if task.approval.has_pending().await {
        return task
            .approval
            .current_request()
            .await
            .map(|req| serde_json::json!({ "kind": "tool", "request": req }));
    }
    if task.plan_approval.is_blocked() {
        if let Some((goal, step_count)) = task.plan_approval.snapshot() {
            return Some(
                serde_json::json!({ "kind": "plan", "goal": goal, "stepCount": step_count }),
            );
        }
    }
    if task.recovery.is_blocked() {
        if let Some(req) = task.recovery.snapshot() {
            return Some(serde_json::json!({ "kind": "recovery", "request": req }));
        }
    }
    None
}

/// 组装一次状态详情（读 run_registry + 探测审批 Hub）。
/// 终态判据的**唯一**出处。词汇取自台账（`run::decide_terminal` 的产出）＋
/// 内存三态兜底，两处都得认，否则会出现"台账已终态而等待方还在轮询"。
///
/// 修这里顺手抓到一个同源缺陷：`wait_task_interactive` 过去只认 `done`/`error`，
/// 用户取消（`cancelled`）与 M1-3① 新增的 `partial`/`blocked` 都不算终态，
/// 于是那几种运行会一直空转到超时才返回。
pub fn is_terminal_status(s: &str) -> bool {
    matches!(
        s,
        "done"
            | "succeeded"
            | "error"
            | "failed"
            | "cancelled"
            | "partial"
            | "blocked"
    )
}

/// 状态签名：够回答"闸换了没有、换成哪一道"，不含大字段。
/// 只从 `build_status_detail` 的产出里取，不另读任何状态源。
fn status_signature(d: &AgentStatusDetail) -> String {
    let (kind, ident) = match &d.pending {
        Some(p) => {
            let kind = p.get("kind").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let req = p.get("request");
            let ident = match kind.as_str() {
                // 审批卡：approvalId 变了就是换了一张卡（同一张不算变化）
                "tool" => req
                    .and_then(|r| r.get("approvalId"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                // 恢复卡：用步骤号 + task_id，避免同一屏反复抖动
                "recovery" => format!(
                    "{}:{}",
                    req.and_then(|r| r.get("step")).and_then(|v| v.as_u64()).unwrap_or(0),
                    req.and_then(|r| r.get("task_id")).and_then(|v| v.as_str()).unwrap_or("")
                ),
                _ => kind.clone(),
            };
            (kind, ident)
        }
        None => (String::new(), String::new()),
    };
    format!(
        "{}|{}|{}|{}|{}",
        d.status, d.waiting_approval, d.recovery_waiting, kind, ident
    )
}

/// 外部驱动的等待原语：阻塞到 `run_id` 的**状态签名变化**、进入终态，或超时。
///
/// 为什么要有它：此前外部驱动只能轮询 `agent_get_status`。真机量过一次
/// 「审批 300s 超时 → 恢复卡 900s 超时」这条链，轮询打了二十多分钟、每轮重新解析
/// 一遍完整状态；而调用方真正要知道的只有"闸换了没有、换成哪一道、原因是什么"。
/// `agent_wait_task` 只认终态与审批挂起，覆盖不到恢复门禁与门禁之间的切换。
///
/// 它**不引入第二套真相来源**：读的就是 `build_status_detail`，与 `agent_get_status`
/// 同一个函数；"变化"由该函数产出的签名比较得出。台账记录被回收（run_id 不存在）
/// 时按 `gone` 返回而不是报错——那正是等待方要知道的结果。
pub async fn wait_for_state_change(
    app: AppHandle,
    runtime: State<'_, AgentRuntime>,
    run_id: String,
    timeout_ms: Option<u64>,
) -> Result<serde_json::Value, String> {
    let timeout = std::time::Duration::from_millis(timeout_ms.unwrap_or(180_000));
    let started = std::time::Instant::now();
    // 进门这一次也要走 gone 分支：调用方拿到一个已回收的 run_id 时，
    // "它没了"就是它要知道的事实，而不是一个错误。
    let base = match build_status_detail(&app, &runtime, &run_id).await {
        Ok(d) => status_signature(&d),
        Err(_) => {
            return Ok(serde_json::json!({
                "changed": false, "reason": "gone", "elapsed_ms": 0u64,
                "before": "gone", "after": "gone", "detail": null,
            }));
        }
    };
    loop {
        let (sig, detail, terminal) = match build_status_detail(&app, &runtime, &run_id).await {
            Ok(d) => {
                let s = status_signature(&d);
                let t = is_terminal_status(&d.status);
                (s, Some(d), t)
            }
            // 台账记录已回收：状态不可再变，按终态返回
            Err(_) => ("gone".to_string(), None, true),
        };
        let elapsed = started.elapsed().as_millis() as u64;
        if terminal {
            return Ok(serde_json::json!({
                "changed": sig != base, "reason": "terminal", "elapsed_ms": elapsed,
                "before": base, "after": sig, "detail": detail,
            }));
        }
        if sig != base {
            return Ok(serde_json::json!({
                "changed": true, "reason": "state_changed", "elapsed_ms": elapsed,
                "before": base, "after": sig, "detail": detail,
            }));
        }
        if started.elapsed() >= timeout {
            return Ok(serde_json::json!({
                "changed": false, "reason": "timeout", "elapsed_ms": elapsed,
                "before": base, "after": sig, "detail": detail,
            }));
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
}

async fn build_status_detail(
    app: &AppHandle,
    runtime: &AgentRuntime,
    run_id: &str,
) -> Result<AgentStatusDetail, String> {
    let rec = {
        let reg = runtime.run_registry.lock().await;
        match reg.get(run_id) {
            Some(r) => r.clone(),
            // 内存注册表里没有这条 run（App 重启、或该 run 由别的进程跑的、或轨迹桶已回收）。
            // 台账才是运行结果的权威存档：回读它，避免出现
            // 「agent_get_run_history 列得出这条 run，agent_get_status 却说不存在」的自相矛盾
            // （MCP 对账 2026-12-03 违例④）。
            None => return ledger_status(app, run_id).await,
        }
    };
    let mut detail = AgentStatusDetail {
        // 台账优先：finalize_run 落库成功后才回填 ledger_status，所以运行中它是 None，
        // 终态后它是权威。内存三态只作兜底（自由会话等没建档的路径）。
        status: rec.ledger_status.clone().unwrap_or_else(|| rec.status.clone()),
        ended_reason: rec.ended_reason.clone(),
        run_id: rec.run_id.clone(),
        agent_id: rec.agent_id.clone(),
        waiting_approval: false,
        recovery_waiting: false,
        pending: None,
        interrupted: false,
        error: None,
        source: "memory",
    };
    if rec.status == "running" {
        if let Some(p) = probe_run_pending(runtime, &rec.agent_id).await {
            if p.get("kind").and_then(|k| k.as_str()) == Some("recovery") {
                detail.recovery_waiting = true;
            } else {
                detail.waiting_approval = true;
            }
            detail.pending = Some(p);
        }
    }
    Ok(detail)
}

/// 台账回读：`run_registry` 已不含该 run 时，用 `agent_run` 行组装状态详情。
///
/// 只报台账有的字段，`source="ledger"` 明确告诉驱动方：`pending` / `waitingApproval`
/// 这三样只活在内存里，此处**恒为 false/None**，"查不到挂起"不等于"没有挂起"。
/// 已终态的 run 本来就不会再有挂起，所以这个空洞只在"run 还在跑但 App 重启过"时出现，
/// 而那正是需要靠台账知道结果的时刻。
async fn ledger_status(app: &AppHandle, run_id: &str) -> Result<AgentStatusDetail, String> {
    let pool = match crate::agent::engine::round_compactor::get_pool(app).await {
        Ok(p) => p,
        Err(_) => return Err(format!("run_id 不存在: {run_id}")),
    };
    let row = sqlx::query(
        "SELECT status, ended_reason, error, agent_id FROM agent_run WHERE run_id = ?",
    )
    .bind(run_id)
    .fetch_optional(&pool)
    .await
    .map_err(|e| format!("台账读取失败：{e}"))?;
    match row {
        Some(r) => Ok(AgentStatusDetail {
            status: r.get::<String, _>("status"),
            ended_reason: r.get::<Option<String>, _>("ended_reason"),
            run_id: run_id.to_string(),
            agent_id: r.get::<String, _>("agent_id"),
            waiting_approval: false,
            recovery_waiting: false,
            pending: None,
            interrupted: false,
            error: r.get::<Option<String>, _>("error"),
            source: "ledger",
        }),
        None => Err(format!("run_id 不存在: {run_id}")),
    }
}

/// 工作台控制塔的单条运行简报（activeRuns 元素；挂起时含 pending 摘要）。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkbenchRunBrief {
    pub run_id: String,
    pub agent_id: String,
    pub session_id: Option<String>,
    pub started_at: i64,
    /// 门禁挂起摘要（`{kind:"tool"|"plan"|"recovery", ...}`），无挂起为 `None`。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending: Option<serde_json::Value>,
}

/// 工作台控制塔总览：全部活跃 run + 跨 run 聚合的待决策挂起。
///
/// 运行态在内存 `run_registry`，SQLite 不可见——前端无法遍历，必须经此命令。
/// 小分队运行态在 `agent_squad_session` 表（status='RUNNING'），由前端 mapper 直查。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkbenchOverview {
    pub active_runs: Vec<WorkbenchRunBrief>,
    /// 仅含当前有门禁挂起的 run（按 started_at 升序，先挂起的排前面）。
    pub pendings: Vec<WorkbenchRunBrief>,
}

/// 工作台控制塔：列出全部活跃 run 与待决策挂起（供工作台页一屏总览）。
#[tauri::command]
pub async fn workbench_overview(
    runtime: State<'_, AgentRuntime>,
) -> Result<WorkbenchOverview, String> {
    let running: Vec<crate::agent::engine::runtime::RunRecord> = {
        let reg = runtime.run_registry.lock().await;
        reg.values()
            .filter(|r| r.status == "running")
            .cloned()
            .collect()
    };
    let mut active_runs = Vec::with_capacity(running.len());
    let mut pendings = Vec::new();
    for rec in &running {
        let pending = probe_run_pending(&runtime, &rec.agent_id).await;
        let brief = WorkbenchRunBrief {
            run_id: rec.run_id.clone(),
            agent_id: rec.agent_id.clone(),
            session_id: rec.session_id.clone(),
            started_at: rec.started_at,
            pending: pending.clone(),
        };
        if pending.is_some() {
            pendings.push(brief.clone());
        }
        active_runs.push(brief);
    }
    pendings.sort_by_key(|b| b.started_at);
    Ok(WorkbenchOverview { active_runs, pendings })
}

/// 自测闭环：按 `run_id` 查询单次运行状态（含审批挂起详情）。
pub async fn get_status_detail(
    app: AppHandle,
    runtime: State<'_, AgentRuntime>,
    run_id: String,
) -> Result<AgentStatusDetail, String> {
    build_status_detail(&app, &runtime, &run_id).await
}

/// 自测闭环：轮询等待 `run_id` 终态；但若任务卡在人工审批，立即带 `interrupted=true`
/// 返回（而非空转到超时），让外部 Agent 进入「提交审批决策 → 继续 wait」循环。
pub async fn wait_task_interactive(
    app: AppHandle,
    runtime: State<'_, AgentRuntime>,
    run_id: String,
    timeout_ms: Option<u64>,
) -> Result<AgentStatusDetail, String> {
    let timeout = std::time::Duration::from_millis(timeout_ms.unwrap_or(300_000));
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let detail = build_status_detail(&app, &runtime, &run_id).await?;
        if is_terminal_status(&detail.status) {
            return Ok(detail);
        }
        if detail.waiting_approval {
            let mut d = detail;
            d.interrupted = true;
            return Ok(d);
        }
        if std::time::Instant::now() >= deadline {
            return Ok(detail);
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
}

/// 自测闭环：按 `run_id` 查询单次运行状态。
#[tauri::command]
pub async fn get_status(
    runtime: State<'_, AgentRuntime>,
    run_id: String,
) -> Result<RunRecord, String> {
    let reg = runtime.run_registry.lock().await;
    match reg.get(&run_id) {
        Some(r) => Ok(r.clone()),
        None => Err(format!("run_id 不存在: {run_id}")),
    }
}

/// 自测闭环：轮询等待 `run_id` 进入终态（done/error），超时返回 Err。
#[tauri::command]
pub async fn wait_task(
    runtime: State<'_, AgentRuntime>,
    run_id: String,
    timeout_ms: Option<u64>,
) -> Result<RunRecord, String> {
    let timeout = std::time::Duration::from_millis(timeout_ms.unwrap_or(300_000));
    let deadline = std::time::Instant::now() + timeout;
    loop {
        {
            let reg = runtime.run_registry.lock().await;
            match reg.get(&run_id) {
                Some(r) if is_terminal_status(&r.status) => {
                    return Ok(r.clone());
                }
                None => return Err(format!("run_id 不存在: {run_id}")),
                _ => {}
            }
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!("等待 run_id={run_id} 超时（{}ms）", timeout.as_millis()));
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
}

/// 工作台观看心跳（审批/门禁梯度判定输入）。
#[tauri::command]
pub async fn squad_watch_heartbeat(squad_id: String) -> Result<(), String> {
    Ok(crate::agent::squad::squad_orchestrator::squad_watch_heartbeat(&squad_id))
}

/// 工作台卸载清除观看标记。
#[tauri::command]
pub async fn squad_watch_off(squad_id: String) -> Result<(), String> {
    Ok(crate::agent::squad::squad_orchestrator::squad_watch_off(&squad_id))
}

/// 手动无人值守开关。
#[tauri::command]
pub async fn squad_set_unattended(squad_id: String, on: bool) -> Result<(), String> {
    Ok(crate::agent::squad::squad_orchestrator::squad_set_unattended(&squad_id, on))
}

/// 工作台审批卡回传成员审批决策。
#[tauri::command]
pub async fn squad_member_approval_resolve(approval_id: String, decision: String) -> Result<bool, String> {
    Ok(crate::agent::hitl::approval::resolve_member_approval(&approval_id, &decision))
}

/// 拉取某编队待审批列表（approvalId, toolName）。
#[tauri::command]
pub async fn squad_pending_approvals(squad_id: String) -> Result<Vec<(String, String)>, String> {
    Ok(crate::agent::hitl::approval::pending_member_approvals(&squad_id))
}

/// 回传审批决策。20260919002：agent_id 缺省时路由到唯一在跑任务（多任务并行须显式传）。
#[tauri::command]
pub async fn submit_approval_decision(
    app: AppHandle,
    runtime: State<'_, AgentRuntime>,
    agent_id: Option<String>,
    decision: ApprovalDecisionInput,
) -> Result<bool, String> {
    // P1-2：无在跑任务（状态束已随上次任务回收）→ 结构化 no_pending（Ok(false)），不再 Err 吓人。
    let task = match runtime.resolve_task_state(agent_id.as_deref()) {
        Ok(t) => t,
        Err(_) => return Ok(false),
    };
    // 「本任务内记住」勾选如今**只对 host 域生效**（写 host_grant 独立表）。
    // 本地域那套任务级授权集已在 M1-3③ 第 4 步撤销：本地卡的 grant_key 恒为 None，
    // 走到这里也不会有非 host: 的 key。仅 approve/takeover 生效；skip 意味着拒绝，不该记住。
    if decision.remember && decision.decision != "skip" {
        if let Some(key) = &decision.grant_key {
            if key.starts_with("host:") {
                // Host 授权域：写 host_grant 独立表（与 local grants 物理分表，key 强制 host: 前缀）
                if let Some(req) = task.approval.pending_request(&decision.approval_id).await {
                    if let Some(meta) = &req.host_meta {
                        // L3 一律不写 host_grant（设计稿 §7.3：仅单次批准或拒绝，禁止记住）
                        let l3 = meta.get("l3").and_then(|v| v.as_bool()).unwrap_or(false);
                        if l3 {
                            tracing::info!("[agent] L3 风险不允许「本任务内记住」，按单次批准处理");
                        } else if let Err(e) = crate::host::authz::remember_grant_from_meta(&app, &task.agent_id, meta).await {
                            tracing::error!("[agent] host_grant 写入失败：{e}");
                        }
                    }
                }
            }
        }
    }
    Ok(task.approval.resolve(decision).await)
}

/// 回传方案推荐选择（Agent 调 `native__ask_user_choice` 挂起后，用户点选唤醒）。
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubmitChoiceInput {
    pub choice_id: String,
    pub option_id: String,
    /// 用户走「其他 / 自定义」自由文本入口时填写的方案文本（可选）。
    #[serde(default)]
    pub custom_text: Option<String>,
}

#[tauri::command]
pub async fn submit_choice_decision(
    runtime: State<'_, AgentRuntime>,
    agent_id: Option<String>,
    input: SubmitChoiceInput,
) -> Result<bool, String> {
    // P1-2：无在跑任务（状态束已随上次任务回收）→ 结构化 no_pending（Ok(false)），不再 Err 吓人。
    let task = match runtime.resolve_task_state(agent_id.as_deref()) {
        Ok(t) => t,
        Err(_) => return Ok(false),
    };
    Ok(task
        .choice
        .resolve(&input.choice_id, &input.option_id, input.custom_text)
        .await)
}

/// 取消当前任务（最佳努力）：置位该 Agent 的取消标志，后台 run_task 流水线与流式拉取循环
/// 会在下一轮边界 / 下一个 SSE chunk 处感知并立即终止，无需额外的任务句柄。
/// 20260919002：按 agent_id 路由（并行任务只停目标 Agent）；agent_id 缺省时取唯一在跑任务。
/// 沙箱守卫状态快照（设置页「沙箱安全」区块读取；台账 P0-3）。
#[tauri::command]
pub fn sandbox_guard_status() -> Result<serde_json::Value, String> {
    Ok(crate::mamba_manager::guard_status_snapshot())
}

#[tauri::command]
pub async fn cancel_agent_task(
    runtime: State<'_, AgentRuntime>,
    agent_id: Option<String>,
) -> Result<(), String> {
    let task = runtime.resolve_task_state(agent_id.as_deref())?;
    task.cancel_flag
        .store(true, std::sync::atomic::Ordering::SeqCst);
    // P1-2：记录取消来源（用户主动）——run 收尾据此写 `cancelled` 终态而非 `done`（修复 F-1）。
    task.cancel_requested
        .store(true, std::sync::atomic::Ordering::SeqCst);
    // 若后台流水线正挂在恢复等待上，同步唤醒（否则取消信号无法跳出 wait 挂起）。
    task.recovery.cancel();
    // 若后台流水线正挂在敏感工具审批上，清空所有 pending 审批（drop Sender →
    // `rx.await` 走拒绝分支），否则「停止」无法跳出审批挂起、任务永久卡住。
    task.approval.cancel_all().await;
    task.choice.cancel_all().await;
    // 若后台流水线正挂在计划审批门禁上，唤醒（否则「停止」无法跳出等待、任务永久卡住）。
    task.plan_approval.cancel();
    tracing::info!(
        "[agent] cancel_agent_task: agent {} 已置位取消标志，后台任务将尽快终止",
        task.agent_id
    );
    Ok(())
}

/// 通用恢复决策入参（resolve_subtask 使用）。
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolveSubtaskInput {
    /// 决策：retry | skip | takeover | change-approach。
    pub decision: String,
    /// 接管 / 改方案时用户的补充指示或新方案（可空；空等价于各自默认回灌诊断重试）。
    #[serde(default)]
    pub guidance: Option<String>,
}

/// 重试当前受阻子任务（步骤级恢复按钮之一）。20260919002：按 agent_id 路由。
#[tauri::command]
pub async fn retry_subtask(
    runtime: State<'_, AgentRuntime>,
    agent_id: Option<String>,
) -> Result<bool, String> {
    // P1-2：无在跑任务（状态束已随上次任务回收）→ 结构化 no_pending（Ok(false)），不再 Err 吓人。
    let task = match runtime.resolve_task_state(agent_id.as_deref()) {
        Ok(t) => t,
        Err(_) => return Ok(false),
    };
    if !task.recovery.is_blocked() {
        return Ok(false); // 当前没有子任务在等待恢复
    }
    task.recovery.resolve(RecoveryDecision::Retry);
    Ok(true)
}

/// 跳过当前受阻子任务，标记为已跳过并继续后续步骤（步骤级恢复按钮之一）。
#[tauri::command]
pub async fn skip_subtask(
    runtime: State<'_, AgentRuntime>,
    agent_id: Option<String>,
) -> Result<bool, String> {
    // P1-2：无在跑任务（状态束已随上次任务回收）→ 结构化 no_pending（Ok(false)），不再 Err 吓人。
    let task = match runtime.resolve_task_state(agent_id.as_deref()) {
        Ok(t) => t,
        Err(_) => return Ok(false),
    };
    if !task.recovery.is_blocked() {
        return Ok(false);
    }
    task.recovery.resolve(RecoveryDecision::Skip);
    Ok(true)
}

/// 通用恢复决策入口：decision ∈ {retry, skip, takeover}，takeover 时携带 guidance。
/// 前端恢复面板三按钮统一经此下发（retry/skip 也可改用专用命令）。
#[tauri::command]
pub async fn resolve_subtask(
    runtime: State<'_, AgentRuntime>,
    agent_id: Option<String>,
    input: ResolveSubtaskInput,
) -> Result<bool, String> {
    // P1-2：无在跑任务（状态束已随上次任务回收）→ 结构化 no_pending（Ok(false)），不再 Err 吓人。
    let task = match runtime.resolve_task_state(agent_id.as_deref()) {
        Ok(t) => t,
        Err(_) => return Ok(false),
    };
    if !task.recovery.is_blocked() {
        return Ok(false);
    }
    let decision = match input.decision.to_lowercase().as_str() {
        "retry" => RecoveryDecision::Retry,
        "skip" => RecoveryDecision::Skip,
        "takeover" => RecoveryDecision::Takeover(input.guidance.unwrap_or_default()),
        "change-approach" => RecoveryDecision::ChangeApproach(input.guidance.unwrap_or_default()),
        other => {
            return Err(format!(
                "未知恢复决策：{other}（应为 retry/skip/takeover/change-approach）"
            ))
        }
    };
    task.recovery.resolve(decision);
    Ok(true)
}

/// 计划审批决策入参（submit_plan_decision 使用）。
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubmitPlanApprovalInput {
    /// 决策：approve | reject | revise。
    pub decision: String,
    /// 修改意见（revise 时携带，可空；空等价于 approve）。
    #[serde(default)]
    pub guidance: Option<String>,
}

/// 计划审批门禁决策入口（Phase 2b-3）：decision ∈ {approve, reject, revise}。
/// 前端「计划确认」弹窗统一经此下发；后端 `run_task` 在规划完成后、执行前挂起等待。
#[tauri::command]
pub async fn submit_plan_decision(
    runtime: State<'_, AgentRuntime>,
    agent_id: Option<String>,
    input: SubmitPlanApprovalInput,
) -> Result<bool, String> {
    // P1-2：无在跑任务（状态束已随上次任务回收）→ 结构化 no_pending（Ok(false)），不再 Err 吓人。
    // 短任务可能在门禁暴露前就跑完，此时收到 false 属正常（勿重试 run_task）。
    let task = match runtime.resolve_task_state(agent_id.as_deref()) {
        Ok(t) => t,
        Err(_) => return Ok(false),
    };
    if !task.plan_approval.is_blocked() {
        return Ok(false);
    }
    let decision = match input.decision.to_lowercase().as_str() {
        "approve" => crate::agent::hitl::plan_approval::PlanApprovalDecision::Approve,
        "reject" => crate::agent::hitl::plan_approval::PlanApprovalDecision::Reject,
        "revise" => crate::agent::hitl::plan_approval::PlanApprovalDecision::Revise(input.guidance.unwrap_or_default()),
        other => {
            return Err(format!(
                "未知计划审批决策：{other}（应为 approve/reject/revise）"
            ))
        }
    };
    task.plan_approval.resolve(decision);
    Ok(true)
}

/// 运行中追加引导入参（`submit_run_guidance` 使用）。
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubmitRunGuidanceInput {
    /// 用户要补的那一句话（≤2000 字，同小分队插话口径）。
    pub content: String,
}

/// 引导入队回执。`effective_at` 恒为 `next_tool_round`：
/// 界面与外部驱动都要看得见"这句是排队，不是打断"。
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SubmitRunGuidanceResult {
    pub guidance_id: String,
    pub run_id: String,
    /// `guidance::inject_status::QUEUED`（库里这一行的初始状态）。
    pub status: &'static str,
    pub effective_at: &'static str,
    /// 信箱里当前排了几条（含本条）——连发时让人看得见队列长度。
    pub pending: usize,
}

/// 引导入队的唯一实现（Tauri 命令与 MCP 工具共用一条，不分叉）。
///
/// 🔴 **刻意不复用 `resolve_subtask`**（P10）：那条链开头是
/// `if !task.recovery.is_blocked() { return Ok(false) }`——运行中没有受阻步骤时它直接早退，
/// "现在插一句"永远送不进去。引导的判据是"这条运行还活着"，不是"有没有卡待答"，
/// 所以走独立命令，只看 `AgentTaskState` 是否存在且信箱已绑定 run。
pub async fn enqueue_run_guidance(
    app: &AppHandle,
    runtime: &AgentRuntime,
    agent_id: Option<&str>,
    content: &str,
    source: &'static str,
) -> Result<SubmitRunGuidanceResult, String> {
    use crate::agent::engine::guidance as guidance;

    // 无在跑任务 → 结构化报错（状态束已随上次任务的 RunningGuard 回收）。
    let task = runtime.resolve_task_state(agent_id)?;
    let note = match task.guidance.claim(content, source, now_ms()) {
        Ok(n) => n,
        Err(e) => {
            tracing::info!("[agent] guidance: 拒收插话 code={} run 归属在状态束里", e.code());
            return Err(e.message());
        }
    };
    let (run_id, bound_agent, session_id) = task
        .guidance
        .binding()
        // claim 已经过这道判据，走到这里为 None 只可能是并发收尾，不是用户发错了。
        .ok_or_else(|| guidance::GuidanceError::NotRunning.message())?;

    // 审计先落库，再让信箱看见（顺序反了就会出现"模型吃过这句话、库里却没有它"）。
    // 落库失败只 warn：观测面不能拦正事（与 `run.rs` 建档同一口径）。
    if let Err(e) =
        guidance::record_queued(app, &note, &run_id, &bound_agent, session_id.as_deref()).await
    {
        tracing::warn!("[agent] guidance: {e}（插话照投，但这条没有审计）");
    }
    task.guidance.commit(note.clone());
    let pending = task.guidance.pending_count();

    events::emit_run_guidance(
        app,
        &events::RunGuidancePayload {
            guidance_id: note.id.clone(),
            run_id: run_id.clone(),
            agent_id: bound_agent.clone(),
            session_id: session_id.clone(),
            status: guidance::inject_status::QUEUED.to_string(),
            source: Some(note.source.to_string()),
            effective_at: Some(guidance::EFFECTIVE_AT.to_string()),
        },
    );
    tracing::info!(
        "[agent] guidance: 插话入队 run={run_id} source={} 第 {pending} 条待投",
        note.source,
    );
    Ok(SubmitRunGuidanceResult {
        guidance_id: note.id,
        run_id,
        status: guidance::inject_status::QUEUED,
        effective_at: guidance::EFFECTIVE_AT,
        pending,
    })
}

/// 运行中追加引导（T5-b 第 2 步）：往一条**正在跑**的单 Agent 运行里插一句话，
/// 这句话排队到下一个工具轮边界生效（不打断当前这一步，拍板依据见方案 E.4 #2）。
/// 入队即落 `agent_run_inject`（status=queued），投递时翻 delivered、
/// 运行先到终点则翻 dropped——"这句到底说没说到"永远是可查的。
#[tauri::command]
#[tracing::instrument(skip_all)]
pub async fn submit_run_guidance(
    app: AppHandle,
    runtime: State<'_, AgentRuntime>,
    agent_id: Option<String>,
    input: SubmitRunGuidanceInput,
) -> Result<SubmitRunGuidanceResult, String> {
    enqueue_run_guidance(
        &app,
        runtime.inner(),
        agent_id.as_deref(),
        &input.content,
        crate::agent::engine::guidance::inject_source::UI,
    )
    .await
}

/// 开始附件分片暂存会话（前端分块上传超大文件，避免在 `run_agent_task` IPC 中内联 base64）。
#[tauri::command]
pub async fn begin_stage_attachment(name: String, mime: String) -> Result<String, String> {
    Ok(crate::agent::engine::context::stage_begin(name, mime))
}

/// 追加一个分片（来自前端 `Uint8Array`，经 Tauri 二进制 IPC 传输）。
#[tauri::command]
pub async fn append_stage_chunk(stage_id: String, data: Vec<u8>) -> Result<(), String> {
    crate::agent::engine::context::stage_append(&stage_id, &data)
}

/// 提交分片暂存：落盘到 `workspace/.attachments/` 并返回最终路径，清理缓冲。
#[tauri::command]
pub async fn commit_stage_attachment(
    stage_id: String,
    workspace: Option<String>,
) -> Result<String, String> {
    crate::agent::engine::context::stage_commit(&stage_id, &workspace)
}

/// 取消分片暂存（前端上传失败 / 超时清理）。
#[tauri::command]
pub async fn abort_stage_attachment(stage_id: String) -> Result<(), String> {
    crate::agent::engine::context::stage_abort(&stage_id);
    Ok(())
}

/// 读取产物预览内容（画布点击产物调用）。路径经 `PathGuard::check` 校验仍位于 workspace 内，
/// 防止越界读取宿主文件。按扩展名返回不同载荷：文本（截断）/ 图片 base64 / 目录列表 / 二进制不可预览。
#[tauri::command]
pub async fn read_artifact(
    path: String,
    workspace: Option<String>,
    max_bytes: Option<u64>,
) -> Result<ReadArtifactResult, String> {
    let ws = workspace.ok_or_else(|| "read_artifact 需要 workspace 参数".to_string())?;
    let ctx = ToolContext {
        workspace: Some(PathBuf::from(&ws)),
        sandbox_enabled: false,
        agent_id: String::new(),
        session_id: None,
        run_id: None,
        http_allowed_hosts: Vec::new(),
        run_outcomes: Default::default(),
        call_id: None,
        step_submit: Default::default(),
        read_cache: None,
            refused_targets: Default::default(),
        step_read_only: false,
        step_reads: Default::default(),
    };
    let abs = match PathGuard::check(&path, &ctx) {
        Ok(p) => p,
        Err(e) => {
            let name = file_name(&path);
            return Ok(ReadArtifactResult {
                path,
                name,
                kind: "error".into(),
                size: 0,
                content: Some(format!("路径校验失败：{e:?}")),
                data_url: None,
                mime: None,
                entries: None,
                truncated: false,
            });
        }
    };
    let name = abs
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("未知文件")
        .to_string();

    let meta = match std::fs::metadata(&abs) {
        Ok(m) => m,
        Err(e) => {
            let kind = if e.kind() == std::io::ErrorKind::NotFound {
                "not_found"
            } else {
                "error"
            };
            return Ok(ReadArtifactResult {
                path: abs.to_string_lossy().into(),
                name,
                kind: kind.into(),
                size: 0,
                content: Some(format!("读取失败：{e}")),
                data_url: None,
                mime: None,
                entries: None,
                truncated: false,
            });
        }
    };

    // 目录：返回子项名称列表。
    if meta.is_dir() {
        let entries = std::fs::read_dir(&abs)
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        return Ok(ReadArtifactResult {
            path: abs.to_string_lossy().into(),
            name,
            kind: "directory".into(),
            size: meta.len(),
            content: None,
            data_url: None,
            mime: None,
            entries: Some(entries),
            truncated: false,
        });
    }

    let ext = abs
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    let mime = guess_mime(&ext);
    let is_image = matches!(
        ext.as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "svg"
    );

    // 图片：读取字节编码为 data URL，前端直接 <img> 渲染。
    if is_image {
        return match std::fs::read(&abs) {
            Ok(bytes) => {
                let b64 = BASE64_STANDARD.encode(&bytes);
                Ok(ReadArtifactResult {
                    path: abs.to_string_lossy().into(),
                    name,
                    kind: "image".into(),
                    size: meta.len(),
                    content: None,
                    data_url: Some(format!("data:{};base64,{}", mime, b64)),
                    mime: Some(mime),
                    entries: None,
                    truncated: false,
                })
            }
            Err(e) => Ok(ReadArtifactResult {
                path: abs.to_string_lossy().into(),
                name,
                kind: "error".into(),
                size: meta.len(),
                content: Some(format!("读取失败：{e}")),
                data_url: None,
                mime: None,
                entries: None,
                truncated: false,
            }),
        };
    }

    // 文本 / 二进制：先尝试按 UTF-8 文本读取（超长截断），失败则视为 binary。
    let limit = max_bytes.unwrap_or(200_000).min(1_000_000);
    let bytes = match std::fs::read(&abs) {
        Ok(b) => b,
        Err(e) => {
            return Ok(ReadArtifactResult {
                path: abs.to_string_lossy().into(),
                name,
                kind: "error".into(),
                size: meta.len(),
                content: Some(format!("读取失败：{e}")),
                data_url: None,
                mime: None,
                entries: None,
                truncated: false,
            });
        }
    };
    match String::from_utf8(bytes) {
        Ok(text) => {
            let truncated = text.len() > limit as usize;
            let preview = if truncated {
                text.chars().take(limit as usize).collect::<String>()
            } else {
                text
            };
            Ok(ReadArtifactResult {
                path: abs.to_string_lossy().into(),
                name,
                kind: "text".into(),
                size: meta.len(),
                content: Some(preview),
                data_url: None,
                mime: Some(mime),
                entries: None,
                truncated,
            })
        }
        Err(_) => Ok(ReadArtifactResult {
            path: abs.to_string_lossy().into(),
            name,
            kind: "binary".into(),
            size: meta.len(),
            content: Some(format!(
                "该文件为二进制（{}），暂不支持内联预览；完整路径：{}",
                mime,
                abs.display()
            )),
            data_url: None,
            mime: Some(mime),
            entries: None,
            truncated: false,
        }),
    }
}

/// 分支重规划入参（画布右键「从此步骤分支」触发）。
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchFromStepInput {
    pub agent_id: String,
    #[serde(default)]
    pub workspace: Option<String>,
    /// 分支起点步骤序号（从该步骤之后重新规划）。
    pub from_step: usize,
    /// 用户触发分支时的目标 / 原因摘要。
    pub goal_summary: String,
    /// 已完成前序步骤的上下文摘要（可选，供规划器复用）。
    #[serde(default)]
    pub prior_context: Option<String>,
    /// 原方案尾部步骤（step > from_step），由前端传回以便对比展示（后端不持运行期规划状态）。
    #[serde(default)]
    pub original_tail: Option<Vec<BranchStep>>,
    /// 额外补充指示（可选）。
    #[serde(default)]
    pub guidance: Option<String>,
}

/// 分支重规划：基于已完成上下文，从 `from_step` 之后重新生成后续步骤 DAG，
/// 与原尾段做双分支对比，经 `agent-plan-branch` 事件推前端画布渲染对比横幅 + 应用按钮。
#[tauri::command]
pub async fn branch_from_step(app: AppHandle, input: BranchFromStepInput) -> Result<(), String> {
    let cfg = load_config(
        &app,
        &input.agent_id,
        input.workspace.clone(),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None, // disabled_plugin_ids：分支规划阶段不剔除插件
        None, // enabled_plugin_ids：分支规划阶段不临时并入插件
        None, // attachments：分支规划阶段不携带附件
        None, // prompt：分支规划无 session，记忆召回保持 ref_count 序
        None, // expected_artifacts：分支规划阶段无产物核对
    )
    .await?;

    let prior = input.prior_context.clone().unwrap_or_default();
    let guidance = input.guidance.clone().unwrap_or_default();
    let prompt = format!(
        "请重新规划任务「从步骤 {} 起」的后续步骤（分支重规划）。\n\n\
        【已完成的前序步骤（step ≤ {}）上下文】：\n{}\n\n\
        【需要重新规划的原因 / 目标】：\n{}{}\n\n\
        请基于上述已完成上下文，产出从步骤 {} 开始的后续步骤 DAG（JSON）。\
        步骤须能独立执行、产出可核验文件；不要重复前序已完成步骤；\
        新步骤的 step 字段从 {} 开始连续编号；保持与原方案一致的拆分粒度。",
        input.from_step + 1,
        input.from_step,
        if prior.is_empty() {
            "（无，或上下文由对话历史提供）"
        } else {
            &prior
        },
        input.goal_summary,
        if guidance.is_empty() {
            String::new()
        } else {
            format!(" 补充指示：{guidance}")
        },
        input.from_step + 1,
        input.from_step + 1,
    );

    // 分支重跑规划：branch_from_step 是独立命令（无运行中 task_state 可达），无取消语义传 None；
    // 规划产出的 DAG 随后经 agent_run_task(plan_override) 执行，彼时任务级取消链路正常生效。
    // 台账 S6：注册链与能力大纲同源——分支规划与 run_task 共用 build_full_registry。
    let registry = crate::agent::engine::runtime::build_full_registry(&app, &cfg);
    let (plan, _, _) = crate::agent::engine::planner::build_plan(
        &cfg,
        &prompt,
        cfg.workspace.as_deref(),
        None,
        &registry,
        None,
    )
    .await;

    // 重编号新分支步骤，续接原步骤序号（from_step+1 起）。
    let base = input.from_step;
    let branch_tasks: Vec<BranchStep> = plan
        .tasks
        .into_iter()
        .enumerate()
        .map(|(i, t)| BranchStep {
            step: base + i + 1,
            task_id: t.task_id,
            title: t.title,
            description: t.description,
            depends_on: t.depends_on,
        })
        .collect();

    let branch = PlanBranchGenerated {
        from_step: input.from_step,
        original_tail: input.original_tail.unwrap_or_default(),
        branch_tasks,
        goal_summary: input.goal_summary.clone(),
    };
    crate::agent::events::emit_plan_branch(&app, &branch);
    tracing::info!(
        "[agent] branch_from_step: 已生成分支（from_step={} 共 {} 步新分支）",
        input.from_step,
        branch.branch_tasks.len()
    );
    Ok(())
}

/// 列举记忆宫殿记忆（对应前端卡片网格）。可选 agent_id / 分类 / 关键词过滤。
#[tauri::command]
pub async fn list_memories(
    app: AppHandle,
    agent_id: Option<String>,
    category: Option<String>,
    query: Option<String>,
) -> Result<Vec<MemoryItem>, String> {
    memory::list_memories(&app, agent_id.as_deref(), category.as_deref(), query.as_deref()).await
}

/// 记忆热力图数据：按日聚合的召回次数（驱动 GitHub 式日历热力图）。
#[tauri::command]
pub async fn get_memory_heatmap(
    app: AppHandle,
    agent_id: Option<String>,
) -> Result<Vec<HeatmapPoint>, String> {
    memory::get_memory_heatmap(&app, agent_id.as_deref()).await
}

/// 锚定记忆入参（anchor_memory 命令）。
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnchorMemoryInput {
    #[serde(default)]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    pub key: String,
    pub content: String,
    #[serde(default)]
    pub category: Option<String>,
    /// true=手动锚定（钉住，anchored=1）；省略或 false=仅沉淀（anchored=0，参与 ref_count 排序但不钉）。
    /// 原生工具 native__anchor_memory 经此传 false，手动 UI 锚定按钮传 true。
    #[serde(default)]
    pub anchored: Option<bool>,
}

/// 锚定（新建/更新）一条记忆：同一 (agent_id, key) 已存在则更新内容，否则插入新记忆。
/// anchored 默认 true（手动「锚定」动作语义为钉住）；原生自动沉淀工具显式传 false 仅做沉淀。
#[tauri::command]
pub async fn anchor_memory(app: AppHandle, input: AnchorMemoryInput) -> Result<MemoryItem, String> {
    memory::anchor_memory(
        &app,
        input.agent_id.as_deref(),
        input.session_id.as_deref(),
        &input.key,
        &input.content,
        input.category.as_deref().unwrap_or("other"),
        input.anchored.unwrap_or(true),
        // 手动 UI 锚定不走质量护栏（用户明确意图，宽松处理）。
        false,
    )
    .await
}

/// M3 蒸馏候选：列出全部 pending（记忆宫殿「待确认」区）。
#[tauri::command]
pub async fn list_memory_candidates(
    app: AppHandle,
) -> Result<Vec<memory::MemoryCandidate>, String> {
    memory::list_memory_candidates(&app).await
}

/// M3 蒸馏候选：采纳（anchor_memory auto_merge 转入正表 + 向量回写）。
#[tauri::command]
pub async fn confirm_memory_candidate(
    app: AppHandle,
    id: String,
) -> Result<MemoryItem, String> {
    memory::confirm_memory_candidate(&app, &id).await
}

/// M3 蒸馏候选：忽略（标 rejected，不再出现）。
#[tauri::command]
pub async fn reject_memory_candidate(app: AppHandle, id: String) -> Result<(), String> {
    memory::reject_memory_candidate(&app, &id).await
}

/// 更新记忆入参（update_memory 命令）。
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateMemoryInput {
    pub id: String,
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
}

/// 更新一条记忆的部分字段（仅更新提供的非空字段）。
#[tauri::command]
pub async fn update_memory(app: AppHandle, input: UpdateMemoryInput) -> Result<MemoryItem, String> {
    memory::update_memory(
        &app,
        &input.id,
        input.key.as_deref(),
        input.content.as_deref(),
        input.category.as_deref(),
    )
    .await
}

/// 删除一条记忆（级联清理其事件日志）。
#[tauri::command]
pub async fn delete_memory(app: AppHandle, id: String) -> Result<(), String> {
    memory::delete_memory(&app, &id).await
}

/// 显式召回一条记忆（引用计数 +1，触发 memory_recalled 事件），用于前端「引用一次」手动埋点。
#[tauri::command]
pub async fn recall_memory(app: AppHandle, id: String) -> Result<MemoryItem, String> {
    memory::recall_memory(&app, &id).await
}

/// 取路径末段文件名（用于错误载荷的 name 字段）。
fn file_name(p: &str) -> String {
    Path::new(p)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("未知文件")
        .to_string()
}

/// 由扩展名推导 MIME 类型（项目未引入 mime 库，手写覆盖常用类型）。
fn guess_mime(ext: &str) -> String {
    match ext {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        "md" | "markdown" => "text/markdown",
        "json" => "application/json",
        "csv" => "text/csv",
        "txt" | "log" => "text/plain",
        "html" | "htm" => "text/html",
        "xml" => "application/xml",
        "py" | "rs" | "js" | "ts" | "tsx" | "jsx" | "go" | "java" | "c" | "cpp" | "h" => "text/plain",
        "xlsx" | "xls" => {
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
        }
        "docx" | "doc" => {
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
        }
        "zip" => "application/zip",
        _ => "application/octet-stream",
    }
    .to_string()
}

// 台账 S3：运行配置装配已抽至 engine::config_loader（load_config）与 squad::config（load_squad），
// 本文件仅保留 Tauri 接口层（参数解析 + 调用）。
use crate::agent::engine::config_loader::load_config;
use crate::agent::squad::config::load_squad;

/// 小分队协作任务入参：指定小分队与用户任务描述。
#[derive(serde::Deserialize)]
pub struct RunSquadTaskInput {
    pub squad_id: String,
    pub prompt: String,
}

/// 启动一次小分队协作任务（编排式 / 流水线 / 群聊 共用入口）。
///
/// 先 `load_squad` 组装 `SquadRuntimeConfig`（含成员人设注入 + 全局 MCP 并入），
/// 再 spawn 后台任务交给 `squad_orchestrator::run_squad_task` 执行（成员各自独立运行、互不共享文件系统）。
#[tauri::command]
#[tracing::instrument(skip_all)]
pub async fn run_squad_task(app: AppHandle, input: RunSquadTaskInput) -> Result<(), String> {
    let squad = load_squad(&app, &input.squad_id).await?;
    let app_clone = app.clone();
    let prompt = input.prompt.clone();
    tauri::async_runtime::spawn(async move {
        // UI 触发：无合同入参、session_id 由 orchestrator 生成（返回值仅用于日志）；
        // wall_clock=false——UI 触发有人在场，门禁等人是产品设计（F013 墙钟仅无人值守装配）。
        let sid = crate::agent::squad::squad_orchestrator::run_squad_task(&app_clone, squad, prompt, None, None, false).await;
        tracing::info!("[squad] UI 触发会话 {sid} 结束");
    });
    Ok(())
}

/// S3 批次3（§4.10）：暂停指定小分队的全部活跃会话（完成当前节点后挂起，状态 paused）。
#[tauri::command]
pub async fn squad_pause(_app: AppHandle, squad_id: String) -> Result<usize, String> {
    Ok(crate::agent::squad::squad_orchestrator::squad_pause_sessions(&squad_id))
}

/// S3 批次3（§4.10）：恢复指定小分队的暂停会话（同进程清标志续跑）。
#[tauri::command]
pub async fn squad_resume(_app: AppHandle, squad_id: String) -> Result<usize, String> {
    Ok(crate::agent::squad::squad_orchestrator::squad_resume_sessions(&squad_id))
}

/// 取消指定小分队的全部活跃会话（小分队 S0-3 取消穿线）：置位 squad 级取消标志，
/// 成员 pipeline / build_plan / 编排侧 call_llm 三层即时生效；返回取消的会话数。
#[tauri::command]
#[tracing::instrument(skip_all)]
pub async fn cancel_squad_task(_app: AppHandle, squad_id: String) -> Result<usize, String> {
    Ok(crate::agent::squad::squad_orchestrator::cancel_squad_sessions(&squad_id))
}

/// S2（§4.6 L1）：计划门禁决议——用户批准 / 拒绝 manual 协作的委派计划。
/// 批准 → 协作继续；拒绝 → 会话以 cancelled 收尾。返回是否命中挂起的门禁。
#[tauri::command]
#[tracing::instrument(skip_all)]
pub async fn squad_plan_approve(
    _app: AppHandle,
    session_id: String,
    approved: bool,
) -> Result<bool, String> {
    Ok(crate::agent::squad::squad_orchestrator::resolve_plan_gate(
        &session_id,
        approved,
    ))
}

/// S2（§4.11）打断说话：向运行中的协作会话目标（任务 id / 成员 agent_id / 角色）插入用户发言。
/// mode：soft（默认，下一安全点生效）| hard（尽快注入，UI 强调）| pre_talk（未启动任务的预嘱）。
/// 返回 inject_id（审计主键，agent_squad_inject 表）。
#[tauri::command]
#[tracing::instrument(skip_all)]
pub async fn squad_inject_send(
    app: AppHandle,
    squad_id: String,
    session_id: String,
    task_id: String,
    content: String,
    mode: Option<String>,
) -> Result<String, String> {
    let pool = get_api_pool(&app).await?;
    crate::agent::squad::squad_orchestrator::squad_inject_send(
        &app,
        &pool,
        &squad_id,
        &session_id,
        &task_id,
        &content,
        mode.as_deref().unwrap_or("soft"),
    )
    .await
}

/// S2（§4.6 L2）：检查点决议——Wave 完成后挂起时用户选择继续（continue）或返工（rework）。
#[tauri::command]
#[tracing::instrument(skip_all)]
pub async fn squad_checkpoint_resolve(
    _app: AppHandle,
    session_id: String,
    decision: String,
) -> Result<bool, String> {
    Ok(crate::agent::squad::squad_orchestrator::resolve_squad_checkpoint(
        &session_id,
        &decision,
    ))
}

/// S2（§4.6 L4）：交付确认——Delivery Pack 生成后用户确认交付（true）或要求修订（false，会话按取消收尾）。
#[tauri::command]
#[tracing::instrument(skip_all)]
pub async fn squad_delivery_resolve(
    _app: AppHandle,
    session_id: String,
    approved: bool,
) -> Result<bool, String> {
    Ok(crate::agent::squad::squad_orchestrator::resolve_squad_delivery(
        &session_id,
        approved,
    ))
}

/// S2（§4.2）小分队成员工具面目录：原生工具全名清单 + 指定智能体实际挂载的 MCP 工具全名。
/// 编辑器工具面 chips 的候选数据源——能力层实时真相，避免前端硬编码工具名漂移。
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SquadToolCatalogView {
    pub native_tools: Vec<String>,
    pub mcp_tools: Vec<String>,
}

#[tauri::command]
#[tracing::instrument(skip_all)]
pub async fn list_squad_tool_catalog(
    app: AppHandle,
    agent_id: Option<String>,
) -> Result<SquadToolCatalogView, String> {
    // 原生工具：注册一次取真名。宿主集与沙箱集各注册一遍取并集（重名覆盖无害），
    // memory_mode 传 active 让 anchor_memory 进入候选；此处仅为候选目录，成员实际可用
    // 集仍由其自身配置 + 工具面裁剪决定。
    let mut reg = crate::agent::engine::tools::ToolRegistry::new();
    let image_gen = crate::agent::engine::native::image_model_available(&app).await;
    crate::agent::engine::native::register_native_tools(&mut reg, &app, false, "active", image_gen);
    crate::agent::engine::native::register_native_tools(&mut reg, &app, true, "active", image_gen);
    let mut native_tools = reg.tool_names();
    native_tools.sort();
    // MCP 工具：该智能体（含全局并入）实际挂载的清单，给全名 mcp__{server}__{tool}。
    let mut mcp_tools: Vec<String> = Vec::new();
    if let Some(aid) = agent_id.as_deref().filter(|s| !s.trim().is_empty()) {
        let cfg = crate::agent::engine::config_loader::load_config(
            &app, aid, None, None, None, None, None, None, None, None, None, None, None, None, None,
        )
        .await?;
        for t in &cfg.mcp_tools {
            mcp_tools.push(format!("mcp__{}__{}", t.mcp_id, t.tool_name));
        }
    }
    mcp_tools.sort();
    mcp_tools.dedup();
    Ok(SquadToolCatalogView { native_tools, mcp_tools })
}

/* ------------------------------------------------------------------ *
 * 小分队 API 触发服务配置（存于 app_config）
 * ------------------------------------------------------------------ */

async fn get_api_pool(app: &AppHandle) -> Result<sqlx::SqlitePool, String> {
    let instances = app.state::<DbInstances>();
    let guard = instances.0.read().await;
    let db_pool = guard
        .get("sqlite:workduo.db")
        .ok_or_else(|| "数据库未连接（sqlite:workduo.db）".to_string())?;
    match db_pool {
        DbPool::Sqlite(p) => Ok(p.clone()),
    }
}

async fn api_read_cfg(pool: &sqlx::SqlitePool, key: &str) -> Option<String> {
    let row = sqlx::query("SELECT value FROM app_config WHERE key = ?")
        .bind(key)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()?;
    row.try_get::<Option<String>, _>("value").ok().flatten()
}

async fn api_upsert_cfg(pool: &sqlx::SqlitePool, key: &str, value: &str) -> Result<(), String> {
    sqlx::query(
        "INSERT INTO app_config (key, value) VALUES (?, ?) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(key)
    .bind(value)
    .execute(pool)
    .await
    .map_err(|e| format!("写入配置失败：{e}"))?;
    Ok(())
}

/// 读取小分队 API 触发服务的当前配置（enabled / port / token）。
#[tauri::command]
pub async fn get_squad_api_config(app: AppHandle) -> Result<SquadApiConfigView, String> {
    let pool = get_api_pool(&app).await?;
    let enabled = api_read_cfg(&pool, "squad_api_enabled").await.as_deref() == Some("true");
    let port = api_read_cfg(&pool, "squad_api_port")
        .await
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(3939);
    let token = api_read_cfg(&pool, "squad_api_token").await.unwrap_or_default();
    Ok(SquadApiConfigView {
        enabled,
        port,
        token,
    })
}

/// 更新小分队 API 触发服务的配置（仅传入的字段生效）。
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SquadApiConfigInput {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub token: Option<String>,
}

#[tauri::command]
pub async fn set_squad_api_config(
    app: AppHandle,
    input: SquadApiConfigInput,
) -> Result<SquadApiConfigView, String> {
    let pool = get_api_pool(&app).await?;
    if let Some(e) = input.enabled {
        api_upsert_cfg(&pool, "squad_api_enabled", if e { "true" } else { "false" }).await?;
    }
    if let Some(p) = input.port {
        api_upsert_cfg(&pool, "squad_api_port", &p.to_string()).await?;
    }
    if let Some(t) = input.token {
        api_upsert_cfg(&pool, "squad_api_token", &t).await?;
    }
    get_squad_api_config(app).await
}

/// 小分队 API 触发服务配置视图。
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SquadApiConfigView {
    pub enabled: bool,
    pub port: u16,
    pub token: String,
}

/// 小分队记忆锚定入参（camelCase 自动反序列化）。
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnchorSquadMemoryInput {
    pub squad_id: String,
    pub agent_id: Option<String>,
    pub session_id: Option<String>,
    pub key: String,
    pub content: String,
    pub category: Option<String>,
}

/// 锚定一条小分队记忆（团队黑板写入路径）。命中同 squad_id+agent_id+key 则强化计数，否则新建。
/// 详见 `memory::anchor_squad_memory`。
#[tauri::command]
pub async fn anchor_squad_memory(app: AppHandle, input: AnchorSquadMemoryInput) -> Result<crate::agent::knowledge::memory::SquadMemoryItem, String> {
    crate::agent::knowledge::memory::anchor_squad_memory(
        &app,
        &input.squad_id,
        input.agent_id.as_deref(),
        input.session_id.as_deref(),
        &input.key,
        &input.content,
        input.category.as_deref().unwrap_or("general"),
        true,
    )
    .await
}

/// 列出某小分队的全部记忆（团队共享 + 成员个人）。
#[tauri::command]
pub async fn list_squad_memories(
    app: AppHandle,
    squad_id: String,
) -> Result<Vec<crate::agent::knowledge::memory::SquadMemoryItem>, String> {
    crate::agent::knowledge::memory::list_squad_memories(&app, &squad_id).await
}

/// 删除一条小分队记忆。
#[tauri::command]
pub async fn delete_squad_memory(app: AppHandle, id: String) -> Result<(), String> {
    crate::agent::knowledge::memory::delete_squad_memory(&app, &id).await
}
// ============================ 知识库 RAG 索引（K1 第四期，设计稿 docs/knowledge-rag-design.md） ============================

/// 前端入参：单资产索引命令（sync / remove 共用）。
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KbAssetInput {
    pub kb_id: String,
    pub asset_id: String,
}

/// 单资产增量同步：前端 kbFs 写入点 fire-and-forget 调用；digest 未变幂等跳过。
#[tauri::command]
pub async fn kb_sync_asset(app: AppHandle, input: KbAssetInput) -> Result<knowledge::KbSyncReport, String> {
    knowledge::sync_asset_index(&app, &input.kb_id, &input.asset_id, false).await
}

/// 级联清理资产向量段（删除资产/文件后调用；幂等）。
#[tauri::command]
pub async fn kb_remove_asset(app: AppHandle, input: KbAssetInput) -> Result<(), String> {
    knowledge::remove_asset_index(&app, &input.kb_id, &input.asset_id).await
}

/// 删除知识库前级联清理该库全部向量段（2026-09-21 缺口修复：防孤儿段残留）。
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KbIdInput {
    pub kb_id: String,
}

#[tauri::command]
pub async fn kb_remove_kb_index(app: AppHandle, input: KbIdInput) -> Result<(), String> {
    knowledge::remove_kb_index(&app, &input.kb_id).await
}

/// 前端入参：全量重建。
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KbRebuildInput {
    pub kb_id: String,
}

/// 全量重建（详情页按钮）：spawn 异步 + agent-kb-index-progress 进度事件；重入保护。
#[tauri::command]
pub async fn kb_rebuild_index(app: AppHandle, input: KbRebuildInput) -> Result<knowledge::KbRebuildAccepted, String> {
    knowledge::spawn_rebuild_kb_index(app, input.kb_id).await
}

/// 台账 D4 第三步：任务交付包导出——把一次已完成 run 的轨迹/产物/KB 引用/审批链/成本
/// 归档为用户选定目录下的自包含交付包（manifest + report.md + trajectory + approvals
/// + sources + artifacts/）。业务逻辑在 agent/delivery.rs，本层只做参数透传。
#[tauri::command]
pub async fn agent_export_run_package(
    app: tauri::AppHandle,
    input: crate::agent::delivery::ExportRunPackageInput,
) -> Result<crate::agent::delivery::ExportRunPackageOutput, String> {
    crate::agent::delivery::export_run_package(&app, &input).await
}

/// 台账 D4 收官：事件级分叉——从已归档 run 的事件时间线选分叉点，
/// 合成「原目标 + 进展摘要」续跑指令（原会话开新一轮走 run(initialContext)）。
#[tauri::command]
pub async fn agent_build_event_fork(
    app: tauri::AppHandle,
    input: crate::agent::delivery::BuildEventForkInput,
) -> Result<crate::agent::delivery::BuildEventForkOutput, String> {
    crate::agent::delivery::build_event_fork(&app, &input).await
}


/* ======================== T5-c 断点续跑的机检 ======================== */

#[cfg(test)]
mod resume_tests {
    use super::resume_block;

    /// 原因词表自洽：不重名、不空、且每一条都是小写下划线（界面按它查文案）。
    /// 加一档忘进 `ALL` 由下面那条前端测试挡（`runs.test.ts` 的续跑原因表）。
    #[test]
    fn resume_reason_vocabulary_is_clean() {
        let mut seen = std::collections::HashSet::new();
        for r in resume_block::ALL {
            assert!(!r.is_empty(), "原因码不许是空串");
            assert!(
                r.chars().all(|c| c.is_ascii_lowercase() || c == '_'),
                "原因码 {r} 不符合小写下划线约定"
            );
            assert!(seen.insert(*r), "原因码 {r} 重复——两个不可续的场景共用了同一个答案");
        }
        assert_eq!(resume_block::ALL.len(), seen.len());
    }

    /// **防复发机检（P5）**：`commands.rs` 这条链路绝不许直接调 `plan_to_graph`。
    ///
    /// 续跑的恢复源是一次性快照（`prepare_resume` → `ResumeSource`）。谁在判定之后、
    /// 开跑之前又去写一次图，`plan_to_graph` 会把同会话的旧节点整体置 obsolete（P5 的
    /// 销毁性），恢复源就在手里被销毁——症状不是报错，而是**静默从空计划续跑**。
    #[test]
    fn resume_never_destroys_its_own_recovery_source() {
        let src = include_str!("commands.rs");
        let body = src.split("#[cfg(test)]").next().unwrap_or(src);
        assert!(
            !body.contains(".plan_to_graph("),
            "commands.rs 里出现了 plan_to_graph 调用——续跑会在读快照之后把快照本身作废（P5）"
        );
        // 次序钉死：先读快照、后起运行。反过来写就是"边跑边拆自己的脚手架"。
        let read = body.find("prepare_resume(&app, &run_id)").expect("prepare_resume 调用点不见了");
        let launch = body
            .find("run_task_ex_with_origin(app, runtime.inner().clone(), input, Some(&run_id))")
            .expect("resume_run 起运行的调用点不见了");
        assert!(read < launch, "必须先读出恢复源快照，再起新运行");
    }

    /// **防复发机检（E.4 #1）**：`resumed_from` 只能由 `resume_run` 这条路写。
    ///
    /// 它刻意不是 `RunAgentTaskInput` 的字段——那是前端与 MCP 都能直接填的入参，
    /// 谁来都能声称"我接着那条跑"，台账就不作数了。能填的入参写出来的不是事实。
    #[test]
    fn resumed_from_has_exactly_one_writer() {
        let src = include_str!("commands.rs");
        let body = src.split("#[cfg(test)]").next().unwrap_or(src);
        // 只有内核接受这个参数，且两个调用点：普通入口恒 None，续跑入口带来源。
        assert_eq!(
            body.matches("resumed_from: Option<&str>").count(),
            1,
            "resumed_from 入参的定义处应当只有一处"
        );
        assert_eq!(
            body.matches("run_task_ex_with_origin(").count(),
            3,
            "1 个定义 + 2 个调用点（run_task_ex 传 None / resume_run 传来源）"
        );
        assert!(body.contains("run_task_ex_with_origin(app, runtime.inner().clone(), input, None)"));
        // 入参结构体里不许出现这个字段
        let input_start = body.find("pub struct RunAgentTaskInput").expect("入参结构体找不到");
        let input_body = &body[input_start..];
        let input_end = input_body.find("\n}").unwrap_or(input_body.len());
        assert!(
            !input_body[..input_end].contains("resumed_from"),
            "RunAgentTaskInput 又多出来一个 resumed_from 字段——外部可填的台账事实不是事实"
        );
    }
}
