//! ReAct 运行时调度引擎（对应方案步骤 3）。
//!
//! 职责（单轮任务）：
//!  1. 由 `AgentRuntimeConfig` 组装 system prompt 与 tools（经 `ExtensionHub::assemble_registry`）；
//!  2. 调云端 OpenAI 兼容 LLM（reqwest 直连，base_url 来自模型配置；客户端不做本地重推理）；
//!  3. 解析 `tool_calls`：按 name 派发到注册表工具，敏感工具经 `ApprovalManager` 挂起等审批；
//!  4. 工具结果回填进 messages，循环直至模型输出纯文本（终态）或达最大轮次；
//!  5. 全程经 `events` 推送 `tool_started/finished`、`text_chunk`、`status` 等，驱动前端 UI。
//!
//! 约束：
//!  - Token 滑动窗口裁剪：messages 超长时裁剪早期历史（保留 system + 最近 N 轮）；
//!  - 熔断保护：单轮工具调用次数上限，防模型死循环；
//!  - 客户端一律走云端 API（与项目架构定调一致）。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::Serialize;
use serde_json::json;
use serde_json::Value;
use tauri::AppHandle;

use crate::agent::hitl::approval::ApprovalManager;
use crate::agent::hitl::choice::ChoiceHub;
use crate::agent::events;
use crate::agent::engine::graph::KnowledgeGraph;
use crate::agent::engine::native;
use crate::agent::engine::tools::ToolContext;
use crate::agent::engine::tools::ToolRegistry;
use crate::agent::types::AgentRuntimeConfig;
use crate::agent::types::PlanDAG;

// S1 拆分（台账 §2.1）：协议纯函数迁至 engine/protocol.rs，此处 re-export 保持调用路径不变。
pub(crate) use crate::agent::engine::protocol::sanitize_message_sequence;
// S1 拆分（台账 §2.1）：LLM 网关层迁至 engine/llm.rs，re-export 保持调用路径不变。
pub(crate) use crate::agent::engine::llm::{call_llm, call_llm_stream};
pub(crate) use crate::agent::engine::llm::StreamOutcome;
// S1 拆分（台账 §2.1）：简单对话路径与工具轮执行迁出，re-export 保持 pipeline 调用路径。
pub(crate) use crate::agent::engine::tool_round::run_tool_calls_round;
use crate::agent::engine::simple_chat::{collect_simple_chat_tools, run_simple_chat};

// ── run 级墙钟兜底（commands.rs 引用；run 预算两阶段软超时，P0-1）──
/// run 级总墙钟上限（默认 30 分钟）：**任何一次 run 都必须在此时间内到达终态**。
///
/// 这是「失败收尾」验收口径的第③层。调用级超时（call_llm / call_llm_stream）只堵住单点，
/// 本层兜住「多步累积过长」或「某条未被调用级超时覆盖的路径挂起」。超时后强制 emit_task_error，
/// 且 `RunningGuard` 随作用域结束 drop → **锁必然释放**。
///
/// 2026-09-23 L2 生态测评（34 用例）实证：600s 预算误杀 12/34 用例——多文件项目 / 多源数据 /
/// Skill+KB 全链路在并发 ≥2 时「正常多步累积」即撞墙（A-M2 串行都要 473s）。本层是**防挂死
/// 兜底**，不应兼做业务 SLA：默认上调 1800s。SIMPLE_CHAT 天然被调用级超时（180s × 有界轮次）
/// 约束，无需更紧的 run 预算——否则层级倒挂（run 预算 < 调用级超时）会先杀合法调用。
const DEFAULT_RUN_MAX_SECS: u64 = 1800;

/// 预算软窗口：run 预算到期前该时长先置位取消标志，复用既有取消基建让流水线
/// 「停止发起新步骤、等在途调用收尾」；到点才由 timeout 硬兜底（内层 future 被 drop）。
pub(crate) const RUN_SOFT_WINDOW: Duration = Duration::from_secs(30);

/// 可用环境变量 `WD_RUN_MAX_SECS` 覆盖（>0 生效）。慢模型环境可调大。
pub(crate) fn run_wall_clock_limit() -> Duration {
    std::env::var("WD_RUN_MAX_SECS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|s| *s > 0)
        .map(Duration::from_secs)
        .unwrap_or_else(|| Duration::from_secs(DEFAULT_RUN_MAX_SECS))
}

/// 工具返回结果物理截断阈值（字符）。防止超大输出撑爆上下文、无谓消耗 Token。
/// 单 Agent 任务级状态束（20260919002 per-agent 隔离）。
///
/// 取消标志 / 审批挂起 / 步骤恢复 / 方案推荐 / 计划审批 / 授权集 / 工具注册表
/// 全部随 agent 走——不同 Agent 的并行任务互不串台（此前全部是全局单例，
/// A 任务的「停止」会误伤 B 任务）。由 `try_acquire_run_lock(agent_id)` 创建或复用，
/// `RunningGuard` Drop 时从注册表移除（复位 running + 回收状态束）。
#[derive(Clone)]
pub struct AgentTaskState {
    pub agent_id: String,
    /// 该 Agent 的并发互斥标志（true = 有任务在跑）。
    pub running: Arc<AtomicBool>,
    /// 任务取消标志（用户点击「停止」时由 `cancel_agent_task` 置 true）。
    pub cancel_flag: Arc<AtomicBool>,
    /// 取消来源（P1-2）：仅用户主动取消时置 true。run 收尾据此把 registry 终态写成
    /// `cancelled` 而非 `done`（修复 F-1：取消后仍显示 done）；预算软收尾不置位本标志。
    pub cancel_requested: Arc<AtomicBool>,
    pub approval: Arc<ApprovalManager>,
    pub recovery: Arc<crate::agent::hitl::recovery::RecoveryHub>,
    pub choice: Arc<ChoiceHub>,
    pub plan_approval: Arc<crate::agent::hitl::plan_approval::PlanApprovalHub>,
    /// 运行中追加引导的信箱（T5-b）。生命周期跟状态束一样，但**归属靠 `begin`/`end`**：
    /// 未绑定运行的信箱拒收插话，避免上一轮没投出去的话串进下一轮。
    pub guidance: Arc<crate::agent::engine::guidance::GuidanceMailbox>,
}

impl AgentTaskState {
    fn new(agent_id: &str) -> Self {
        Self {
            agent_id: agent_id.to_string(),
            running: Arc::new(AtomicBool::new(false)),
            cancel_flag: Arc::new(AtomicBool::new(false)),
            cancel_requested: Arc::new(AtomicBool::new(false)),
            approval: Arc::new(ApprovalManager::new()),
            recovery: crate::agent::hitl::recovery::RecoveryHub::new(),
            choice: Arc::new(ChoiceHub::new()),
            plan_approval: crate::agent::hitl::plan_approval::PlanApprovalHub::new(),
            guidance: crate::agent::engine::guidance::GuidanceMailbox::new(),
        }
    }
}

/// 运行时共享状态（托管于 Tauri State，供命令访问）。
///
/// 20260919002：任务级状态全部下沉到 `AgentTaskState`（per-agent），本结构仅保留
/// 「per-agent 状态注册表」与「run 注册表」两块路由设施。
#[derive(Clone)]
pub struct AgentRuntime {
    /// per-agent 任务状态束注册表（key = agent_id）。
    /// 锁抢占（`try_acquire_run_lock`）按 agent 查/建；`RunningGuard` Drop 时移除。
    pub tasks: Arc<std::sync::Mutex<HashMap<String, AgentTaskState>>>,
    /// 自测闭环运行注册表：run_id → 单次运行记录。仅由 `run_task_ex` 写入，
    /// 供 `get_status`/`wait_task` 轮询，不改变既有 `run_agent_task` 行为（其 run_id 为 None，不入表）。
    pub run_registry: Arc<tokio::sync::Mutex<HashMap<String, RunRecord>>>,
}

/// 自测闭环的单次运行记录，关联一次 `run_task_ex` 调用。
#[derive(Clone, Serialize)]
pub struct RunRecord {
    pub run_id: String,
    pub agent_id: String,
    pub session_id: Option<String>,
    pub round_id: Option<String>,
    /// 状态机（粗化三态）：`running` → `done` | `error` | `cancelled`。
    /// 只用于既有终态判定；**对外报告运行结果一律用 `ledger_status`**。
    pub status: String,
    /// 台账 `agent_run.status` 的权威终态（`succeeded` | `partial` | `blocked` | …），
    /// 由 `run::finalize_run` 在落库成功后回填。
    ///
    /// 为什么要单独一个字段：M1-3① 给台账加了 `partial` / `completed_with_skips`，
    /// 但内存态仍是三态粗化副本，于是 MCP 的 `agent_get_status` 把"有步骤被跳过、
    /// 没干完"报成 `done`。外部驱动只信它的话，就会把部分成功当完全成功——
    /// 真机 2026-12-03 实测到这一步：工具报 done，台账是 partial。
    pub ledger_status: Option<String>,
    /// 台账 `agent_run.ended_reason`（`done` | `completed_with_skips` | `orphaned` | …）。
    pub ended_reason: Option<String>,
    pub started_at: i64,
    pub finished_at: Option<i64>,
    pub error: Option<String>,
}

/// 并发互斥守卫：生命周期结束（正常退出 / 取消 / 异常 / panic）时自动复位该 Agent 的
/// `running` 并从注册表回收状态束。持有 `Arc<AtomicBool>`（而非借用），以便跨 `spawn`
/// 闭包移动（'static 要求）；这样无论任务从哪条路径结束，都不会遗留 `running=true`
/// 把该 Agent 的后续任务永久挡在门外。
pub(crate) struct RunningGuard {
    flag: Arc<AtomicBool>,
    tasks: Arc<std::sync::Mutex<HashMap<String, AgentTaskState>>>,
    agent_id: String,
}
impl Drop for RunningGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::SeqCst);
        if let Ok(mut tasks) = self.tasks.lock() {
            tasks.remove(&self.agent_id);
        }
    }
}

/// 插话信箱收尾守卫（T5-b）：`run_task` 退出时把仍未投递的引导标成 dropped 并广播。
///
/// 挂在 `run_task` 作用域而不是 `RunningGuard` 上，是因为本函数有七条提前 return
/// （T5-a 数过）外加 panic 与预算 abort 两条非正常出口——守卫 Drop 覆盖全部，
/// 逐条出口手工调用只能覆盖写代码时想到的那几条。
struct GuidanceFlushGuard {
    app: AppHandle,
    mailbox: Arc<crate::agent::engine::guidance::GuidanceMailbox>,
}

impl Drop for GuidanceFlushGuard {
    fn drop(&mut self) {
        let binding = self.mailbox.binding();
        let notes = self.mailbox.end();
        if notes.is_empty() {
            return;
        }
        let Some((run_id, agent_id, session_id)) = binding else {
            tracing::warn!("[agent] run_task 收尾：{} 条插话取不到归属，未回写状态", notes.len());
            return;
        };
        tracing::info!(
            "[agent] run_task 收尾：{} 条运行中插话没赶上安全点，记未送达（run={run_id}）",
            notes.len(),
        );
        let app = self.app.clone();
        let ids: Vec<String> = notes.iter().map(|n| n.id.clone()).collect();
        // 从 Drop 里派后台任务：sync 上下文 spawn 后台回写是本文件既有做法
        // （见 `events::emit_task_done`），不阻塞退出。
        // run 作用域显式重注（不靠 Drop 发生时的环境作用域——panic/abort 那条路上它可能已经退出），
        // 否则 `dropped` 事件会落进 "" 桶，外部驱动就查不到这句为什么没投出去。
        tauri::async_runtime::spawn(events::with_run_id_scope(
            run_id.clone(),
            async move {
                crate::agent::engine::guidance::settle_injects(
                    &app,
                    &ids,
                    crate::agent::engine::guidance::inject_status::DROPPED,
                    &run_id,
                    &agent_id,
                    session_id.as_deref(),
                )
                .await;
            },
        ));
    }
}

impl AgentRuntime {
    pub fn new() -> Self {
        Self {
            tasks: Arc::new(std::sync::Mutex::new(HashMap::new())),
            run_registry: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        }
    }

    /// 抢占指定 Agent 的并发互斥锁（spawn 前主闸门，20260919002 per-agent 粒度）。
    /// 成功返回该 Agent 的任务状态束 + `RunningGuard`（收尾时自动复位并回收）；
    /// 该 Agent 已有任务在跑返回 `None`——调用方应同步 `Err` 给前端，
    /// 而非返回 `Ok(())` 后把任务静默忽略（UX 修复：连点「运行」可见「已有任务在运行」）。
    /// **不同 Agent 互不影响**：A 在跑不挡 B。
    pub fn try_acquire_run_lock(&self, agent_id: &str) -> Option<(AgentTaskState, RunningGuard)> {
        let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        let state = tasks
            .entry(agent_id.to_string())
            .or_insert_with(|| AgentTaskState::new(agent_id));
        if state
            .running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            Some((
                state.clone(),
                RunningGuard {
                    flag: state.running.clone(),
                    tasks: self.tasks.clone(),
                    agent_id: agent_id.to_string(),
                },
            ))
        } else {
            None
        }
    }

    /// 按需路由任务状态束：显式 agent_id 精确查找；缺省时取「唯一在跑」的任务
    /// （决策/取消命令的平滑兼容——单任务场景前端可不传 agent_id，多任务时必须显式传）。
    pub fn resolve_task_state(&self, agent_id: Option<&str>) -> Result<AgentTaskState, String> {
        let tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        match agent_id {
            Some(id) => tasks.get(id).cloned().ok_or_else(|| {
                format!("智能体 {id} 当前没有运行中的任务（状态束已随上次任务回收）")
            }),
            None => {
                let running: Vec<&AgentTaskState> =
                    tasks.values().filter(|t| t.running.load(Ordering::SeqCst)).collect();
                match running.len() {
                    1 => Ok(running[0].clone()),
                    0 => Err("当前没有运行中的任务".into()),
                    _ => Err(format!(
                        "有 {} 个任务并行在跑，请指定 agent_id 以路由决策",
                        running.len()
                    )),
                }
            }
        }
    }

    /// 按 agent_id 精确取任务状态束（任务内工具执行时使用，如 ask_user_choice 的
    /// choice 中枢路由）；该 Agent 无运行中任务返回 None。
    pub fn task_state(&self, agent_id: &str) -> Option<AgentTaskState> {
        self.tasks.lock().unwrap_or_else(|e| e.into_inner()).get(agent_id).cloned()
    }

    /// 启动一轮任务（被 `run_agent_task` 命令调用，后台 spawn）。
    ///
    /// **调用约束**：本方法**仅允许**由 `run_agent_task` 在持有 `run_task` 运行锁
    /// （`try_acquire_run_lock()` 返回的 `RunningGuard`）之后调用。并发互斥的唯一真源
    /// 是 `run_agent_task` 入口处那次抢锁——本方法内部不再做任何补抢/忽略判断，
    /// 故不可被其他路径直接调用（否则会绕过闸门、产生双流水线并发）。
    #[allow(unreachable_code)]
    pub async fn run_task(
        &self,
        app: &AppHandle,
        cfg: AgentRuntimeConfig,
        prompt: String,
        plan_override: Option<PlanDAG>,
        pre_completed: std::collections::HashSet<String>,
        initial_context: String,
        task: &AgentTaskState,
    ) {
        // 0) 新一轮任务开始：清除上一轮可能残留的取消标志。
        // P0-4 洞二修复：抢锁成功到真正执行之间隔着异步 load_config（commands.rs），该窗口内的
        // 「停止」会置位 cancel_flag/cancel_requested——无条件复位会把它静默吞掉。改为：
        // cancel_requested 已置位（窗口内取消；上轮残留已由 spawn 包装收尾复位，见 commands.rs）
        // 则保留置位，下方既有取消检查点（规划完成后等）将立即触发取消终态。
        // 「上一次取消未生效就立刻发起新任务」的误杀防护由运行锁承接：上轮未收尾时新任务
        // 抢不到运行锁，能进到这里的本轮必然始于收尾复位之后。
        if task.cancel_requested.load(Ordering::SeqCst) {
            tracing::warn!(
                "[agent] run_task: 检测到启动窗口内的取消置位（load_config 期间点停止），本轮直接按取消处理"
            );
        } else {
            task.cancel_flag.store(false, Ordering::SeqCst);
            task.cancel_requested.store(false, Ordering::SeqCst);
        }
        // 新一轮开始：清空前一轮可能残留的恢复挂起态（避免上轮 cancel 残留误导前端面板）。
        task.recovery.reset();
        // 同步清空计划审批 hub：cancel() 会无条件把 decision 置为 Cancel，若当时没有
        // 等待者消费（如用户在非门禁阶段点了停止），残留的 Cancel 会被**下一个任务**的
        // wait() 第一轮 take 走 → 新任务刚进门禁就被误判「用户取消」终止（真机 2026-09-17
        // 出现两次）。与 cancel_flag / recovery 的启动重置同源同必要。
        task.plan_approval.reset();

        // 0.15) 认领这一轮（T5-c · E.4 #4）：引擎从这里开始为它干活，所以归属戳由引擎盖。
        // 不盖的话 `sweep_orphan_rounds` 只能"要么全不清、要么全清"——而它选的是全清，
        // 于是运行途中一次清扫就能把正在跑的一轮收尾成已结束。
        if let Some(round_id) = cfg.round_id.as_deref() {
            crate::agent::engine::round_compactor::claim_round(app, round_id).await;
        }

        // 0.2) 运行中追加引导（T5-b）：先把信箱绑到这一次 run 上，再挂收尾守卫。
        //
        // 归属 id 只能从这里取：`events::current_run_id()` 是 commands.rs 在 spawn 顶层注入的
        // task_local，两条运行链路（`run_agent_task` / `run_task_ex`）注的是同一个 rid，
        // 也正是 `agent_run` 台账用的那个**真** run_id。刻意不用 `cfg.round_id`——那是 P3
        // 说的"一名两义"源头，插话审计要跟台账同源。（T5-c 起下面的 `ToolContext.run_id`
        // 也改成取同一个值，两处不再是"一处真一处顶替"。）
        // 取不到就不绑定：未绑定的信箱拒收插话（见 `guidance::claim`）。
        let guidance_rid = events::current_run_id();
        if guidance_rid.is_empty() {
            tracing::warn!("[agent] run_task: run 作用域未注入，本轮不接受运行中插话");
        } else {
            let leftover = task
                .guidance
                .begin(&guidance_rid, &cfg.agent_id, cfg.session_id.as_deref());
            if !leftover.is_empty() {
                // 复用旧状态束的竞态窗口（见 `guidance::begin`）：上一轮的插话标成未送达，
                // 不许静默消失——留在库里当 queued 就是谎称"还会投出去"。
                let app_bg = app.clone();
                let rid_bg = guidance_rid.clone();
                let agent_bg = cfg.agent_id.clone();
                let ids: Vec<String> = leftover.iter().map(|n| n.id.clone()).collect();
                tauri::async_runtime::spawn(events::with_run_id_scope(
                    rid_bg.clone(),
                    async move {
                        crate::agent::engine::guidance::settle_injects(
                            &app_bg,
                            &ids,
                            crate::agent::engine::guidance::inject_status::DROPPED,
                            &rid_bg,
                            &agent_bg,
                            None,
                        )
                        .await;
                    },
                ));
            }
        }
        // 任一出口退出 run_task（正常收尾 / 七条提前 return / panic / 预算到点被 abort）
        // 都把没投出去的插话标成 dropped。写成守卫而不是在每条出口各调一次：
        // T5-a 已经数过这里有七条提前收口，再让每个新增分支背一遍"记得清信箱"必然漏。
        let _guidance_flush = GuidanceFlushGuard {
            app: app.clone(),
            mailbox: task.guidance.clone(),
        };

        // 0.1) 动态重算并回写 tools_tokens：按当前已解析的 MCP/Skill 工具数覆盖写入会话表，
        //    中途移除 Skill / 停用（解绑）MCP 后，下一轮会自动下调；重新绑定则上调。
        if let Some(sid) = &cfg.session_id {
            crate::agent::engine::round_compactor::persist_tools_tokens(
                app,
                sid,
                cfg.mcp_tools.len(),
                cfg.skill_tools.len(),
            )
            .await;
        }

        // 1) 组装工具注册表（台账 S6 收敛：原生 + kb + MCP + 插件 + Host 统一在
        //    build_full_registry 注册——run_task / 分支规划 / squad 成员规划三处共用，
        //    注册链单一事实源；每次调用产出全新 registry，per-run 隔离语义不变）。
        let registry = build_full_registry(app, &cfg);
        tracing::info!(
            "[agent] run_task: 工具注册完成，共 {} 个工具（原生 + Skill + MCP + 插件）",
            registry.get_tools_for_llm().len()
        );

        // 2) 工作空间上下文
        let ws = cfg.workspace.as_ref().map(std::path::PathBuf::from);
        // T5-c（修 P3）：`ToolContext.run_id` 从此只装**真** run id（与台账、插话审计、
        // host 授权键同源），不再拿 `cfg.round_id` 顶替。取不到 run 作用域时留 None，
        // 由 `host::authz` 的空键闸兜住——空串当授权键用等于"所有无 run 的运行共享授权"。
        let ctx = ToolContext {
            workspace: ws,
            sandbox_enabled: cfg.allow_sandbox,
            agent_id: cfg.agent_id.clone(),
            session_id: cfg.session_id.clone(),
            run_id: if guidance_rid.is_empty() { None } else { Some(guidance_rid.clone()) },
            http_allowed_hosts: cfg.http_allowed_hosts.clone(),
            run_outcomes: Default::default(),
            call_id: None,
            step_submit: Default::default(),
            // B01：read_cache / step_read_only / step_reads 只在 pipeline 路径注入
            // （run_pipeline / run_subtask 各自置换），此处保持默认。
            read_cache: None,
            refused_targets: Default::default(),
            step_read_only: false,
            step_reads: Default::default(),
        };

        // ────────────────────────────────────────────────────────────────────
        // 三层流水线调度（新架构）：意图分流 → DAG 规划 → 微 ReAct 流水线执行。
        // 下方旧的全局大 ReAct 循环已废弃（if false 留档，验证后删除）。
        // ────────────────────────────────────────────────────────────────────

        // 会话背景（2026-09-26 指代断链修复）：意图分类器与规划器此前只看得到当前一句话，
        // 「搜索这个国家的详细信息」这类含指代的输入被误判/误规划。加载一次（滚动摘要 +
        // 最近用户原话，已排除本轮），两处共用；无会话或 DB 未就绪时为 None，链路照常。
        let session_background = crate::agent::engine::context::load_session_background(app, &cfg).await;

        // 阶段一：意图分流（规则短路优先，灰色地带走轻量 LLM 分类）。
        // 第二个返回值是这次分类自己烧掉的 token（T4-a 补的账，旧实现直接丢弃）。
        let (mut intent, intent_usage) = crate::agent::engine::intent::classify_intent(&cfg, &prompt, Some(&task.cancel_flag), session_background.as_deref()).await;
        // KB 已绑定 + SIMPLE_CHAT → 简单对话快路径（20260922 #1）：run_simple_chat 现已携带
        // native__kb_search 工具（kb_ids 非空时构造实例），纯 KB 问答跳过规划直接「检索→综合」，
        // 不再强制转 COMPOSITE（旧设计因空工具集导致 KB 不可检索而强制转换；网关慢时规划调用
        // 纯属开销，实测可达 1~3 分钟）。requires_tool 保留为语义标记，requires_planning=false。
        // 台账 S1 回归修复：SIMPLE_CHAT 工具面 = registry 中全部「ReadSafe + Local 域」工具——
        // 旧实现只挂 native__kb_search，@ 提及临时启用的 MCP（如 AnySearch）在简单对话路径
        // 被静默丢弃，模型无搜索工具可用。过滤规则：ReadSafe（写/执行/审批类工具不进简单路径，
        // 风险面不扩大）+ Local 域（host__ 的 HostAuthz 门禁在复合路径调度层，简单路径没有
        // 该门，绝不挂载）。kb 未绑定时 MCP/只读工具同样可用。
        let simple_tools = collect_simple_chat_tools(&registry);
        if !simple_tools.is_empty() && intent.is_simple_chat() {
            tracing::info!(
                "[agent] run_task: 意图=SIMPLE_CHAT → 简单对话路径携带 {} 个 ReadSafe 工具（kb/MCP/只读 native；跳过规划）",
                simple_tools.len()
            );
            intent.requires_tool = true;
            intent.requires_planning = false;
            intent.requires_artifact = false;
        }
        events::emit_intent_classified(app, &intent);
        tracing::info!(
            "[agent] run_task: 意图判定 = {} reason={} risk={} 需规划={} 需工具={} 需审批={}",
            intent.intent_type,
            clip(&intent.reason, 200),
            intent.risk_level,
            intent.requires_planning,
            intent.requires_tool,
            intent.requires_approval,
        );

        // T1（2026-12-03）：**剥夺意图分类影响门禁的权力**。
        // 原先这里会在 `requires_approval || is_high_risk()` 时把 workspace_auto / full_access
        // 拉回 controlled。而那两个输入的来源是：模型自报的 `risk_level` + 一张扫用户原话的
        // 关键词表（`intent::RISK_HINTS`）。于是"安全收紧"的可信度取决于措辞——
        // 用户写「帮我整理一下配置」不收紧，写「部署一下」白收紧，而两者真正做的事可能完全相反。
        // 审批判据在 M1 已经收成一条链：**能力档位（gate::decide）× 现场目标位置（gate::escalate）**，
        // 两条读的都是动作（工具档位、真实路径、退出码）而不是文本；越界写与出网在自治档照样问人。
        // ⇒ 这层既冗余又不可靠，删除。真实放宽只有一处：显式选了自治/完全权限的角色
        //   不再被文本拉回受控档——那一档本来就是用户自己选的。
        // 回退：恢复此处对 cfg.run_mode 的一次改写即可（一个 if），不涉及其他模块。
        // 注：不再向前端推送意图分类状态（技术细节，用户不需要）；仅保留后端日志便于排查。
        tracing::info!(
            "[agent] run_task: 意图 = {} 风险={} 需规划={} 需工具={}（不推送前端；风险与需审批**不参与门禁判定**）",
            intent.intent_type,
            intent.risk_level,
            intent.requires_planning,
            intent.requires_tool,
        );
        // 判定输入固化进配置：流水线执行工具轮时据此与工具档位、目标位置决定是否挂起审批。
        let mut cfg = cfg;
        tracing::info!(
            "[agent] run_task: 核心参数 agent={} mode={} allow_sandbox={} memory_mode={:?} workspace={:?} intent={} risk={}",
            cfg.agent_id, cfg.run_mode.as_str(), cfg.allow_sandbox, cfg.memory_mode, cfg.workspace, intent.intent_type, intent.risk_level,
        );

        // 分支 A：简单对话 → 单次流式输出，0 工具介入，终态即结束。
        // 注意：分支重跑（plan_override 存在）时即便意图被分为 simple_chat 也强制走复合路径，
        // 因为用户已显式给出待执行的 DAG，必须进入流水线。
        if intent.is_simple_chat() && plan_override.is_none() {
            // 意图分类的开销作为种子传进去——简单对话分支没有 plan_usage 可并，
            // 不传这笔就又丢了。
            run_simple_chat(app, &cfg, &prompt, &task.cancel_flag, &simple_tools, intent_usage).await;
            // T2：简单对话分支同样要收尾体检。早先我只在复合分支后面挂了钩子，
            // 结果"回答一句就结束"的运行完全跳过了检查——而配置面的承诺是"每次运行收尾都执行"。
            // 承诺说过就要兑现：要么两处都跑，要么改文案；这里选跑（成本低，且漏跑正是台账说谎）。
            run_health_gate(app, &cfg).await;
            return;
        }

        // 分支 B：复合任务 → 阶段二任务拆解规划。
        // §3.2 分支重跑：若前端已提供 plan_override，直接采用（跳过 LLM 规划，token 计 0）。
        // 注：不再向前端推送「正在规划任务步骤…」状态（用户不需要该提示），仅保留后端日志。
        tracing::info!("[agent] run_task: 进入复合任务规划阶段");
        let is_branch_rerun = plan_override.is_some();
        let (mut plan, mut plan_usage, mut plan_raw) = if let Some(po) = plan_override {
            tracing::info!(
                "[agent] run_task: 采用前端分支计划（共 {} 步，其中 {} 步预完成跳过），跳过 LLM 规划",
                po.tasks.len(),
                pre_completed.len()
            );
            (po, (0u64, 0u64), String::new())
        } else {
            crate::agent::engine::planner::build_plan(&cfg, &prompt, cfg.workspace.as_deref(), Some(&task.cancel_flag), &registry, session_background.as_deref()).await
        };
        // 意图分类那笔开销并入规划阶段（T4-a）。位置刻意放在取消检查之前：
        // 规划完就被取消的运行同样真金白银付过这两次调用，漏掉它就是"取消的账不算"。
        plan_usage.0 += intent_usage.0;
        plan_usage.1 += intent_usage.1;

        // 规划期间用户可能已点击取消：规划完成后立即检查，避免拉起无意义的流水线。
        if task.cancel_flag.load(Ordering::SeqCst) {
            tracing::info!("[agent] run_task: 规划完成后检测到取消信号，终止任务");
            // 同属"提前收尾"这一类（T5-a 修 P2 的同类落点）：这一轮有计划、零执行，
            // 不落材料的话库里就是一轮空转录。图还没开，故 graph=None（步骤一律 pending）。
            Self::persist_aborted_round(app, &cfg, &prompt, &plan, None, "任务已被用户取消（规划完成后）").await;
            events::emit_status(app, "⛔ 任务已被用户取消");
            events::emit_task_done(app, plan_usage.0, plan_usage.1);
            return;
        }

        // ── Phase 2b-3 计划审批门禁 + allow 规则层 ──
        // 判据只有一条，来自运行模式，不再扫计划标题里的关键词：
        //   - 只读规划：计划必须交用户点头——这一档的承诺是"本轮只许想和看"，
        //     批准即把本次运行升到「受控执行」，否则批准后仍处处被拒（空转）；
        //   - 其余三档：计划本身不设门禁，风险由执行期逐工具的
        //     `gate::decide`（能力档位）× `gate::escalate`（现场位置）拦。
        // 分支重跑（plan_override 已存在）视为用户已确认，跳过门禁。
        let auto_skip = !is_branch_rerun && cfg.run_mode != crate::agent::hitl::gate::RunMode::PlanOnly;
        if auto_skip {
            tracing::info!(
                "[agent] run_task: 模式 {} 不设计划门禁，规划后直接执行（风险由逐工具判定拦）",
                cfg.run_mode.as_str()
            );
        } else if !is_branch_rerun {
            loop {
                if task.cancel_flag.load(Ordering::SeqCst) {
                    tracing::info!("[agent] run_task: 计划审批等待期间检测到取消信号，终止任务");
                    Self::persist_aborted_round(
                        app,
                        &cfg,
                        &prompt,
                        &plan,
                        None,
                        "任务已被用户取消（抵达计划门禁时取消标志已置位）",
                    )
                    .await;
                    events::emit_status(app, "⛔ 任务已被用户取消");
                    events::emit_task_done(app, plan_usage.0, plan_usage.1);
                    return;
                }
                // 15007 闸 1：计划门禁处对整个 DAG 做策略评估——**这里产出的清单只是给用户读计划时的预告**
                // （来源是步骤标题+描述的关键词匹配，见 policy::evaluate_plan_step）。
                // 它不是授权：批准的语义在下方 440 行起写得很清楚「批准计划不再预授权清单里的操作」，
                // 执行期是否挂起仍由 gate::decide（档位）× gate::escalate（实际目标位置）决定。
                // T1④：上面这句原先写的是"批准即一次性授权整计划（清单写入 grants）"——
                // 那是 M1-3③ 撤掉任务级授权集（50336bd）之前就成立的行为，注释留在原地等于骗后来人。
                let sensitive_ops = crate::agent::engine::policy::evaluate_plan(&plan);
                let req = crate::agent::hitl::plan_approval::PlanApprovalRequest {
                    goal_summary: plan.goal_summary.clone(),
                    plan: plan.clone(),
                    sensitive_ops: sensitive_ops.clone(),
                };
                events::emit_plan_approval_needed(app, &req);
                task.plan_approval.request(req);
                // T5-a（修 P1）：计划门禁是**唯一没有超时兜底**的挂起——`PlanApprovalHub::wait`
                // 会一直等到用户回话，"在等人点头 6 小时"全部发生在这里。
                // 不置位台账，运行记录页与 MCP 都只能看见 `running`，于是"它在等你"与
                // "它在干活"这两种完全不同的处境在库里长得一模一样。
                let decision = crate::agent::run::awaiting_decision(
                    app,
                    crate::agent::run::AwaitingInfo::new(
                        "plan",
                        format!("计划确认：{}（{} 步）", plan.goal_summary, plan.tasks.len()),
                    ),
                    task.plan_approval.wait(&task.cancel_flag),
                )
                .await;
                match decision {
                    crate::agent::hitl::plan_approval::PlanApprovalDecision::Approve => {
                        task.plan_approval.reset();
                        // 批准计划**不再预授权**清单里的操作。过去这里会把整份敏感清单
                        // 写进任务级授权集，执行期同信号一律免打扰——那个键是信号粒度
                        // （`credential:.env`），不含路径也不含操作，等于批准一次就放过
                        // 整类操作。清单仍然随卡片展示，让用户看得见"接下来要动什么"，
                        // 但每一次越界仍要单独点头。
                        // 只读规划档的计划被点头，意思就是"照这个计划动手"。不升档的话
                        // 下一步每个写都被 decide 拒掉，模型只会重试到熔断——拒绝原因里
                        // 承诺的恰恰是"先把计划交用户确认"。升档只对**本次运行**生效。
                        if cfg.run_mode == crate::agent::hitl::gate::RunMode::PlanOnly {
                            cfg.run_mode = crate::agent::hitl::gate::RunMode::Controlled;
                            tracing::info!("[agent] run_task: 只读规划档计划已批准 → 本次运行升为 controlled");
                            events::emit_status(app, "✅ 计划已确认，本次运行按「受控执行」进行");
                        }
                        break;
                    }
                    crate::agent::hitl::plan_approval::PlanApprovalDecision::Reject => {
                        task.plan_approval.reset();
                        tracing::info!("[agent] run_task: 计划被用户拒绝，整体终止任务");
                        // 拒绝也是提前收尾（同类落点）：这一轮用户看得见"我拒了哪份计划"，
                        // 库里却什么都不留的话，下一轮的历史重建就把这次拒绝读丢了。
                        Self::persist_aborted_round(
                            app,
                            &cfg,
                            &prompt,
                            &plan,
                            None,
                            "任务计划已被用户拒绝，已终止",
                        )
                        .await;
                        events::emit_status(app, "✋ 任务计划已被用户拒绝，已终止");
                        events::emit_task_done(app, plan_usage.0, plan_usage.1);
                        return;
                    }
                    crate::agent::hitl::plan_approval::PlanApprovalDecision::Revise(guidance) => {
                        task.plan_approval.reset();
                        // 空指引等价于 Approve：直接放行，避免无意义死循环。
                        if guidance.trim().is_empty() {
                            tracing::info!("[agent] run_task: 计划审批收到空修改意见，按批准处理");
                            if cfg.run_mode == crate::agent::hitl::gate::RunMode::PlanOnly {
                                cfg.run_mode = crate::agent::hitl::gate::RunMode::Controlled;
                            }
                            break;
                        }
                        tracing::info!("[agent] run_task: 计划审批收到修改意见，重新规划：{}", clip(&guidance, 200));
                        events::emit_status(app, "🔄 已收到修改意见，正在重新规划…");
                        let revised_prompt = format!("{}\n\n用户修改意见：{}", prompt, guidance);
                        let (np, nu, nr) =
                            crate::agent::engine::planner::build_plan(&cfg, &revised_prompt, cfg.workspace.as_deref(), Some(&task.cancel_flag), &registry, session_background.as_deref()).await;
                        plan = np;
                        plan_usage.0 += nu.0;
                        plan_usage.1 += nu.1;
                        plan_raw = nr;
                        // 重新规划期间可能取消：完成即重新进入门禁循环。
                        if task.cancel_flag.load(Ordering::SeqCst) {
                            tracing::info!("[agent] run_task: 重新规划期间检测到取消信号，终止任务");
                            Self::persist_aborted_round(
                                app,
                                &cfg,
                                &prompt,
                                &plan,
                                None,
                                "任务已被用户取消（按修改意见重新规划期间）",
                            )
                            .await;
                            events::emit_status(app, "⛔ 任务已被用户取消");
                            events::emit_task_done(app, plan_usage.0, plan_usage.1);
                            return;
                        }
                        continue;
                    }
                    crate::agent::hitl::plan_approval::PlanApprovalDecision::Cancel => {
                        task.plan_approval.reset();
                        tracing::info!("[agent] run_task: 计划审批等待期间用户取消，终止任务");
                        Self::persist_aborted_round(
                            app,
                            &cfg,
                            &prompt,
                            &plan,
                            None,
                            "任务已被用户取消（计划审批等待期间）",
                        )
                        .await;
                        events::emit_status(app, "⛔ 任务已被用户取消");
                        events::emit_task_done(app, plan_usage.0, plan_usage.1);
                        return;
                    }
                }
            }
        }

        events::emit_plan_generated(app, &plan);
        // 规划阶段模型原始输出作为 plan 层思考推送给轨迹视图（与执行期 exec / 收尾 selfcheck 分层区分）。
        if !plan_raw.trim().is_empty() {
            events::emit_thinking_chunk(app, &clip(&plan_raw, 2000), true, "plan");
        }
        // 规划阶段已产生 token 消耗，立即推送一次实时用量（后续各子任务完成再累加推送）。
        events::emit_token_update(app, plan_usage.0, plan_usage.1);

        // 阶段三：流水线隔离执行（子任务独立上下文、产物管道、失败重试 3 次）。
        // 图驱动：打开（或新建）本工作空间的统一实体图，把规划写入图，运行时状态由图承载。
        let mut graph = match KnowledgeGraph::open(cfg.workspace.as_deref()) {
            Ok(g) => g,
            Err(e) => {
                tracing::error!("[agent] run_task: 打开实体图失败：{e}");
                // 同类落点（提前收尾 must 留材料）：这一步连图都没开，能落的只有计划正本；
                // 失败原因写进正文，别让它看起来像"用户没等到回答"。
                Self::persist_aborted_round(
                    app,
                    &cfg,
                    &prompt,
                    &plan,
                    None,
                    &format!("运行未能启动：打开实体图失败：{e}"),
                )
                .await;
                events::emit_task_error(app, &format!("打开实体图失败：{e}"));
                return;
            }
        };
        let session_id = cfg
            .session_id
            .clone()
            .unwrap_or_else(|| format!("sess_{}", now_ms()));
        // runId 落节点（T5-c）：续跑要能把"这一次运行写的计划"从同会话的其它计划里拣出来。
        graph.plan_to_graph(&plan, &session_id, &guidance_rid);
        // §3.2 分支重跑：把预完成的 head 步骤标记为 completed（流水线跳过执行），
        // 并补发 step_finished 让前端画布标记为「已完成」。
        let plan_total = plan.tasks.len();
        for tid in &pre_completed {
            if let Some(nid) = graph.find_task_node(&session_id, tid) {
                graph.set_task_status(&nid, "completed");
                let (step, title) = match graph.get_node(&nid) {
                    Some(n) => (
                        n.props.get("step").and_then(|v| v.as_u64()).unwrap_or(0) as usize,
                        n.props
                            .get("title")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                    ),
                    None => (0, String::new()),
                };
                events::emit_step_finished(
                    app,
                    step,
                    plan_total,
                    &title,
                    true,
                    "（沿用已完成结果，分支重跑跳过）",
                    false,
                    "（沿用已完成结果，未做客观校验）",
                    true,
                );
            }
        }
        // 分支重跑基底：initial_context 作为产物管道初始摘要，供 tail 步骤续接 head 成果。
        if !initial_context.is_empty() {
            graph.set_session_initial_context(&session_id, &initial_context);
        }
        // T5-b 第 1 步：把小分队的插话接线搬到单 Agent。消费点**不是新造的**——
        // `pipeline.rs` 工具轮边界那段（注释原话「绝不撕裂工具调用」）一直在等一个钩子，
        // 此前这里硬传 `None`。闭包只做三件事：排空信箱 → 渲染文案 → 把"已投递"异步回写，
        // 不阻塞执行轮（同小分队 `squad_orchestrator.rs` 的 live inject 钩子形状）。
        //
        // 同时接上 `carried_guidance`（T5-b 真机补的那一半）：每个步骤是独立的微 ReAct 上下文，
        // 只在前者里出现一次的引导会随该步骤一起结束，后面的步骤根本不认它。
        let guidance_hook: Option<crate::agent::engine::pipeline::InjectHook> =
            if guidance_rid.is_empty() {
                None
            } else {
                let app_c = app.clone();
                let mb = task.guidance.clone();
                let rid_c = guidance_rid.clone();
                let agent_c = cfg.agent_id.clone();
                let session_c = cfg.session_id.clone();
                Some(Arc::new(move || {
                    let notes = mb.drain();
                    if notes.is_empty() {
                        return Vec::new();
                    }
                    let msgs: Vec<String> = notes
                        .iter()
                        .map(|n| crate::agent::engine::guidance::format_guidance_user_msg(&n.content))
                        .collect();
                    let app2 = app_c.clone();
                    let rid2 = rid_c.clone();
                    let agent2 = agent_c.clone();
                    let session2 = session_c.clone();
                    let ids: Vec<String> = notes.iter().map(|n| n.id.clone()).collect();
                    // 🔴 后台回写必须重注 run 作用域：`tokio::spawn` 不继承 task_local
                    // （events.rs 的 F014 回归锚写的就是这件事），不包的话
                    // `agent-run-guidance` 事件会落进 "" 桶——`agent_get_run_trace` 查不到，
                    // 真机 2026-12-04 第一次跑判据就栽在这里（库里有行、trace 里没事件）。
                    tauri::async_runtime::spawn(events::with_run_id_scope(
                        rid2.clone(),
                        async move {
                            crate::agent::engine::guidance::settle_injects(
                                &app2,
                                &ids,
                                crate::agent::engine::guidance::inject_status::DELIVERED,
                                &rid2,
                                &agent2,
                                session2.as_deref(),
                            )
                            .await;
                        },
                    ));
                    msgs
                }))
            };
        let carried_guidance: Option<crate::agent::engine::pipeline::CarriedGuidance> =
            if guidance_rid.is_empty() {
                None
            } else {
                let mb = task.guidance.clone();
                Some(Arc::new(move || mb.carried_block()))
            };
        let result = crate::agent::engine::pipeline::run_pipeline(
            app,
            &cfg,
            &registry,
            &ctx,
            &task.approval,
            &mut graph,
            &session_id,
            &task.cancel_flag,
            &task.recovery,
            false,
            // S2（§4.11）→ T5-b：单 Agent 路径现在有自己的插话信箱（None 只剩一种情况：
            // run 作用域没注入，那时连审计归属都没有，接上钩子也记不了送达）。
            guidance_hook.as_ref(),
            carried_guidance.as_ref(),
        )
        .await;
        // 收尾：保存会话子图快照（完整子图，供后续检索/复盘）。
        graph.snapshot(&session_id);

        // 用户中途取消：跳过正常收尾（不做记忆沉淀、不跑活体检、不推终稿正文），
        // 但**必须先回填轮次材料**再 return（T5-a 修 P2）。
        if result.cancelled {
            tracing::info!("[agent] run_task: 流水线检测到取消信号，已提前收尾");
            let task_usage = (plan_usage.0 + result.usage.0, plan_usage.1 + result.usage.1);
            // 问题 1 修复：按取消来源分流文案——用户主动停止保持原文案；
            // 无人值守恢复超时（cancel_reason=Some）带出系统自动取消原因，不再误报「用户取消」。
            let status_msg = match &result.cancel_reason {
                None => "⛔ 任务已被用户取消".to_string(),
                Some(r) => format!("⛔ {r}"),
            };
            Self::persist_aborted_round(
                app,
                &cfg,
                &prompt,
                &plan,
                Some((&graph, &session_id)),
                status_msg.trim_start_matches('⛔').trim(),
            )
            .await;
            events::emit_status(app, &status_msg);
            events::emit_task_done(app, task_usage.0, task_usage.1);
            return;
        }

        // 强制记忆模式：流水线成功收尾后，引擎级确定性沉淀（不依赖模型是否主动调工具）。
        if cfg.memory_mode == "forced" && result.success {
            // M0 输入增强：final_text 面向用户只含「已生成/更新 X」模板行（产物型步骤的
            // summary 被去 AI 味规则丢弃），提炼器无米下锅 → 追加各步 summary 作提炼素材。
            // 烧钱护栏（2026-09-18 审计）：长任务步骤多/摘要长时全量拼接会顶高这次单发调用的
            // input——提炼记忆不需要逐字全文，各段裁剪到够提炼即可。
            let mut settle_input = crate::agent::engine::runtime::clip(result.final_text.trim(), 4000);
            if !result.step_summaries.is_empty() {
                settle_input.push_str("\n\n各步骤产出详情：\n");
                for (i, s) in result.step_summaries.iter().enumerate() {
                    settle_input.push_str(&format!("{}. {}\n", i + 1, crate::agent::engine::runtime::clip(s.trim(), 600)));
                }
            }
            // 补料（2026-09-18 实测）：模型常把长期约定写进 .wd_mem/ 文件而不调 anchor_memory，
            // summary 又偷懒（「本步骤完成。」）→ 提炼器无米下锅误判无可沉淀。把本轮写入
            // .wd_mem/ 的文件内容带给提炼器，forced 模式才能从文件内容补齐记忆宫殿条目。
            if !result.wd_mem_notes.is_empty() {
                settle_input.push_str("\n\n本轮写入记忆区（.wd_mem/）的文件内容摘录：\n");
                for (path, content) in result.wd_mem_notes.iter() {
                    settle_input
                        .push_str(&format!("【{}】\n{}\n", path, crate::agent::engine::runtime::clip(content, 1200)));
                }
            }
            Self::forced_memory_settle(app, &cfg, &plan.goal_summary, &settle_input).await;
        }

        // T2 活体回路：run 收尾执行工程自己声明的构建/测试/lint 检查（见 `run_health_gate`）。
        run_health_gate(app, &cfg).await;

        // 阶段四：合并全局执行视图，切片流式推送终态文本（#20260918011 工作空间模式打字机：
        // 原实现一次性整段下发，观感「一起输出」；改为与自由会话同款逐片流式，推完再收尾 done）。
        Self::stream_final_text(app, &result.final_text, &task.cancel_flag).await;
        events::emit_text_chunk(app, "", true);

        // token 用量 = 规划 + 各子任务累计，写回会话表并随事件带出。
        let task_usage = (plan_usage.0 + result.usage.0, plan_usage.1 + result.usage.1);
        events::emit_task_done(app, task_usage.0, task_usage.1);
        if let Some(sid) = &cfg.session_id {
            crate::agent::engine::round_compactor::persist_session_tokens(app, sid, task_usage.0, task_usage.1).await;
        }

        // 持久化精简协议日志（宏观意图 + 步骤规划 + 最终交付），入库前自检防孤儿消息。
        if let Some(round_id) = &cfg.round_id {
            let mut compact_round = vec![
                json!({ "role": "user", "content": prompt.clone() }),
                json!({
                    "role": "assistant",
                    "content": format!(
                        "[任务规划：{}（{} 步）]\n{}",
                        plan.goal_summary,
                        plan.tasks.len(),
                        plan.tasks.iter().map(|t| format!("步骤{}：{}", t.step, t.title)).collect::<Vec<_>>().join("；")
                    )
                }),
                json!({ "role": "assistant", "content": result.final_text.clone() }),
            ];
            sanitize_message_sequence(&mut compact_round);
            match serde_json::to_string(&compact_round) {
                Ok(raw_json) => {
                    tracing::info!(
                        "[agent] run_task: 回填精简 raw_messages_json（round={} 大小={}字符）",
                        round_id,
                        raw_json.chars().count(),
                    );
                    crate::agent::engine::round_compactor::persist_round_raw(app, round_id, &raw_json).await;
                    crate::agent::engine::round_compactor::persist_round_answer_if_empty(app, round_id, &result.final_text).await;
                    // #8 per-run：取当前 run 的桶（task_local 注入的 run_id）。
                    let rid = crate::agent::events::current_run_id();
                    let trace_thinking = crate::agent::events::trace_thinking_snapshot(&rid);
                    let trace_tools = crate::agent::events::trace_tool_calls_summary_json(&rid);
                    crate::agent::engine::round_compactor::persist_round_process_if_empty(app, round_id, &trace_thinking, &trace_tools).await;
                }
                Err(e) => tracing::error!("[agent] run_task: 序列化精简 raw_messages_json 失败：{e}"),
            }
            if let Some(sid) = &cfg.session_id {
                crate::agent::engine::round_compactor::bump_session_turns(app, sid).await;
                crate::agent::engine::round_compactor::trigger_background_compaction(app, &cfg, sid).await;
            }
        } else {
            tracing::info!("[agent] run_task: 无 round_id，跳过精简 raw_messages_json 回填");
        }
        return;

    }

    /// 提前收尾时把「这一轮跑到哪了」回填进轮次表（T5-a · 修 P2）。
    ///
    /// 旧实现的五个提前 `return`（流水线取消 / 规划完就被取消 / 计划被拒 / 计划审批期间取消 /
    /// 打开实体图失败）全部发生在回填 `raw_messages_json` 那段**之前**，于是这些运行在库里
    /// 留下一轮空转录：会话表有这轮、正文与步骤列全空。续跑若照这份材料接下去，
    /// 就是**静默从空上下文开始**——比"不能续跑"更坏（方案附录 E.1 P2）。
    ///
    /// 落的是引擎此刻**已经有**的三样，不新增表也不新增列：
    ///  ① 计划正本（目标 + 步骤清单）；
    ///  ② 每步的真实状态与摘要——读图节点（`plan_to_graph` / `set_task_status` 一直在增量落盘），
    ///     没进到流水线的那几条分支图还没建，就按计划原样列成 `pending`，不假装有执行痕迹；
    ///  ③ 取消前真发生过的思考流与工具调用明细（per-run 轨迹桶，此刻还没回收）。
    ///
    /// 🔴 续跑的射程（写进正文，不让人误以为取消的运行能逐字恢复）：接得住"哪一步做完了、
    /// 产出是什么"，接不住"那一步里模型逐条说过什么"——后者要 `run_subtask` 把每步 messages
    /// 交回来（P6 的根治，属 T5-c），本轮不假称有。
    async fn persist_aborted_round(
        app: &AppHandle,
        cfg: &AgentRuntimeConfig,
        prompt: &str,
        plan: &PlanDAG,
        graph: Option<(&KnowledgeGraph, &str)>,
        note: &str,
    ) {
        let Some(round_id) = cfg.round_id.clone() else {
            tracing::info!("[agent] run_task: 提前收尾且无 round_id（自由会话），跳过轮次材料回填");
            return;
        };
        // ② 每步实况：图是唯一事实源，这里只读不写。
        let mut steps: Vec<Value> = graph
            .map(|(g, sid)| {
                g.session_tasks(sid)
                    .into_iter()
                    .filter(|n| n.props.get("status").and_then(|v| v.as_str()) != Some("obsolete"))
                    .map(|n| {
                        json!({
                            "step": n.props.get("step").and_then(|v| v.as_u64()).unwrap_or(0),
                            "title": n.props.get("title").and_then(|v| v.as_str()).unwrap_or(""),
                            "status": n.props.get("status").and_then(|v| v.as_str()).unwrap_or("pending"),
                            "summary": n.props.get("summary").and_then(|v| v.as_str()).unwrap_or(""),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        if steps.is_empty() {
            // 图里一个节点都没有（早于阶段三，或图与计划不同源）→ 退回计划正本。
            steps = plan
                .tasks
                .iter()
                .map(|t| json!({ "step": t.step, "title": t.title, "status": "pending", "summary": "" }))
                .collect();
        }
        let step_lines = steps
            .iter()
            .map(|s| {
                let summary = s.get("summary").and_then(|v| v.as_str()).unwrap_or("");
                let tail = if summary.trim().is_empty() {
                    String::new()
                } else {
                    format!("｜{}", clip(summary.trim(), 400))
                };
                format!(
                    "步骤{}「{}」={}{}",
                    s.get("step").and_then(|v| v.as_u64()).unwrap_or(0),
                    s.get("title").and_then(|v| v.as_str()).unwrap_or(""),
                    s.get("status").and_then(|v| v.as_str()).unwrap_or("pending"),
                    tail
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let done = steps
            .iter()
            .filter(|s| s.get("status").and_then(|v| v.as_str()) == Some("completed"))
            .count();
        let mut compact_round = vec![
            json!({ "role": "user", "content": prompt }),
            json!({
                "role": "assistant",
                "content": format!(
                    "[任务规划：{}（{} 步）]\n{}",
                    plan.goal_summary,
                    plan.tasks.len(),
                    plan.tasks
                        .iter()
                        .map(|t| format!("步骤{}：{}", t.step, t.title))
                        .collect::<Vec<_>>()
                        .join("；")
                )
            }),
            json!({
                "role": "assistant",
                "content": format!(
                    "[运行中止：{note}]\n已完成 {done}/{} 步，逐步实况：\n{step_lines}\n\
                     （以上取自取消那一刻的图与计划正本，可用于接着跑；\
                     各步内部的逐条消息未落盘，续跑只能接步骤状态，接不回步骤内的对话。）",
                    plan.tasks.len()
                )
            }),
        ];
        sanitize_message_sequence(&mut compact_round);
        let steps_json = serde_json::to_string(&steps).unwrap_or_else(|_| "[]".to_string());
        let raw_json = match serde_json::to_string(&compact_round) {
            Ok(j) => j,
            Err(e) => {
                tracing::error!("[agent] run_task: 提前收尾序列化轮次转录失败：{e}");
                return;
            }
        };
        tracing::info!(
            "[agent] run_task: 提前收尾回填轮次（round={round_id} 步骤={} 转录={}字符 取消原因={note}）",
            steps.len(),
            raw_json.chars().count(),
        );
        // 顺序与正常收尾一致：raw 带 end_time（这一轮就此收口），其余三样都只在列空时写，
        // 不覆盖前端更完整的 updateRound 回填。
        crate::agent::engine::round_compactor::persist_round_raw(app, &round_id, &raw_json).await;
        crate::agent::engine::round_compactor::persist_round_plan_steps_if_empty(app, &round_id, &steps_json)
            .await;
        crate::agent::engine::round_compactor::persist_round_answer_if_empty(app, &round_id, &format!("⛔ {note}"))
            .await;
        let rid = crate::agent::events::current_run_id();
        crate::agent::engine::round_compactor::persist_round_process_if_empty(
            app,
            &round_id,
            &crate::agent::events::trace_thinking_snapshot(&rid),
            &crate::agent::events::trace_tool_calls_summary_json(&rid),
        )
        .await;
    }

    /// 终态文本切片流式推送（#20260918011 工作空间模式打字机）：复合任务此前把聚合后的最终回复
    /// 一次性整段下发（前端观感「一起蹦出来」，与自由会话的逐字流式不一致）。这里沿用同款
    /// `text_chunk` 协议按字符块切片推送（总量自适应，约 1.5~2s 推完），推送完再由调用方收尾
    /// `done=true`；长回复不会拖到几十秒（片长随总量放大）。取消标志置位后立即停止推送。
    /// 注意：一律按 `chars()` 切分（中文多字节安全，禁止 &s[..n] 字节切片）。
    async fn stream_final_text(app: &AppHandle, text: &str, cancel: &Arc<AtomicBool>) {
        if text.is_empty() {
            return;
        }
        let chars: Vec<char> = text.chars().collect();
        let total = chars.len();
        // 目标约 120 片：片长随总量放大（长回复加速，保证总时长可控），最小 2 字符/片
        let step = std::cmp::max(2, (total + 119) / 120);
        let mut i = 0usize;
        while i < total {
            if cancel.load(Ordering::SeqCst) {
                break;
            }
            let end = std::cmp::min(total, i + step);
            let piece: String = chars[i..end].iter().collect();
            events::emit_text_chunk(app, &piece, false);
            i = end;
            tokio::time::sleep(std::time::Duration::from_millis(16)).await;
        }
    }

    /// 强制记忆模式的引擎级确定性沉淀：流水线成功收尾后，引擎自己调 LLM 总结本次任务可复用的长期记忆，
    /// 直接落库 `agent_memories`（anchored=false，仅沉淀、参与 ref_count 排序），不依赖模型是否主动调工具。
    /// 这是「强制」档与「主动」档的本质区别——前者是能力层后置步骤，必然发生；后者仅靠提示引导，模型自主决定。
    async fn forced_memory_settle(
        app: &AppHandle,
        cfg: &AgentRuntimeConfig,
        goal_summary: &str,
        final_text: &str,
    ) {
        let sys = "你是智能体的长期记忆提炼器。你的任务是把一次完成的任务中**可跨会话复用**的稳定知识，提炼成若干条长期记忆。\
只沉淀真正值得长期保留的：用户明确表达的偏好/约束、已确认的技术决策/架构约定、踩过的坑与规避方式、可复用代码/脚本模式。\
不要沉淀一次性任务步骤、临时草稿、当轮琐碎状态。\
注意：交付内容里可能存在「预算耗尽收尾、暂定完成、建议人工复核」字样的步骤——这类步骤未经行为级验收，\
提炼时只采纳用户显式表达的约定/偏好本身，不要把暂定步骤的执行结果当作已验证事实写入记忆。";
        let user = format!(
            "本次任务目标：\n{}\n\n最终交付内容：\n{}\n\n提炼判定规则（严格遵循）：\n\
1. 若本次创建/修改的文件中包含「团队约定 / 编码规范 / 用户偏好 / 流程 / 技术决策」类内容，**必须**将其提炼为记忆条目（分类通常为 user_pref 或 decision）——此情形禁止回答「无」。\n\
2. 若用户在对话中明确表达了偏好或约束，同样必须提炼。\n\
3. 仅当任务纯属一次性执行（如验证环境、跑临时脚本）且确实没有任何稳定知识产出时，才回复「无」。\n\n\
若无值得长期沉淀的内容，只回复一个字「无」。\n\
否则按每行一条输出，格式严格为：关键词 | 分类 | 记忆内容\n\
其中分类取 decision（决策）/ code_pattern（代码模式）/ user_pref（用户偏好）/ architecture（架构）/ fix（避坑）/ other（其他）之一。",
            goal_summary, final_text
        );
        let messages = vec![
            serde_json::json!({ "role": "system", "content": sys }),
            serde_json::json!({ "role": "user", "content": user }),
        ];
        // 提炼是确定性任务：temperature=0 抑制小模型输出波动
        // （实测 gemma4 同 prompt 三次 34/614/35 token 波动，0.7 下频繁偷懒回「无」）。
        let mut settle_cfg = cfg.clone();
        if let Some(obj) = settle_cfg.llm_config.as_object_mut() {
            obj.insert("temperature".into(), serde_json::json!(0));
        }
        match call_llm(&settle_cfg, &messages, &[], None).await {
            Ok((resp, _usage)) => {
                let content = resp
                    .get("choices")
                    .and_then(|c| c.get(0))
                    .and_then(|c| c.get("message"))
                    .and_then(|m| m.get("content"))
                    .and_then(|c| c.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if content == "无" || content.is_empty() {
                    tracing::info!("[agent] forced_memory_settle: 模型判定无可沉淀记忆");
                    return;
                }
                let mut count = 0usize;
                let mut skipped = 0usize;
                for line in content.lines() {
                    let line = line.trim();
                    if line.is_empty() {
                        continue;
                    }
                    let parts: Vec<&str> = line.splitn(3, '|').map(|s| s.trim()).collect();
                    if parts.len() < 3 || parts[0].is_empty() || parts[2].is_empty() {
                        continue;
                    }
                    let key = parts[0];
                    let category = parts[1];
                    let body = parts[2];
                    // M0 质量护栏：短 key / 短 content / 模板复述句 / 非法分类直接丢弃，不落库。
                    if let Err(reason) =
                        crate::agent::knowledge::memory::validate_forced_entry(key, category, body)
                    {
                        tracing::debug!(
                            "[agent] forced_memory_settle: 跳过低质量条目（{}，key={}）",
                            reason,
                            key
                        );
                        skipped += 1;
                        continue;
                    }
                    match crate::agent::knowledge::memory::anchor_memory(
                        app,
                        Some(&cfg.agent_id),
                        cfg.session_id.as_deref(),
                        key,
                        body,
                        category,
                        false,
                        // 引擎强制沉淀属自动路径，走质量护栏（去噪合并 + 强校验）。
                        true,
                    )
                    .await
                    {
                        Ok(_) => count += 1,
                        Err(e) => tracing::warn!(
                            "[agent] forced_memory_settle: 锚定失败（key={}）：{e}",
                            key
                        ),
                    }
                }
                tracing::info!(
                    "[agent] forced_memory_settle: 强制沉淀 {} 条记忆（跳过 {} 条低质量）",
                    count,
                    skipped
                );
            }
            Err(e) => tracing::warn!("[agent] forced_memory_settle: 总结 LLM 调用失败：{e}"),
        }
    }

}


/// 组装一次任务的完整工具注册表（台账 S6 收敛点）。
///
/// 原生 + 知识库 + MCP + 本地插件 + Host 五路统一在此注册——`run_task` /
/// 分支规划（commands）/ squad 成员规划（orchestrator）三处共用，注册链单一事实源：
/// 新增工具族只改这里，注册结果经 `ToolRegistry::planner_digest()` 自动进入规划器
/// 能力大纲（提示与能力同源，不再人工双维护）。
/// 每次调用产出全新 `ToolRegistry`，per-run 隔离语义不变。
pub fn build_full_registry(app: &AppHandle, cfg: &AgentRuntimeConfig) -> ToolRegistry {
    let mut base = ToolRegistry::new();
    // 沙箱模式下不注册 execute_command（宿主 shell），能力层与提示层保持一致
    native::register_native_tools(&mut base, app, cfg.allow_sandbox, &cfg.memory_mode, cfg.image_gen_enabled);
    // 知识库检索工具（K2）：仅在绑定了知识库时注册（提示与能力同源）
    native::register_kb_search_tool(&mut base, app, cfg.kb_ids.clone());
    // MCP：按 mcp_id 分组，逐 server 注册（复用现有 mcp::call_mcp_tool 透传）
    let mut by_server: std::collections::BTreeMap<
        String,
        Vec<crate::agent::plugins::mcp_adapter::MountedMcpTool>,
    > = Default::default();
    for t in &cfg.mcp_tools {
        by_server.entry(t.mcp_id.clone()).or_default().push(t.clone());
    }
    for (server, tools) in by_server {
        crate::agent::plugins::mcp_adapter::register_mcp_into(&mut base, &server, tools);
    }
    // 本地插件（P2）：cfg.plugin_tools 非空时注册为 custom__<identifier> 工具；
    // 为空时零影响（register_plugins_into 对空切片不做事）。
    crate::agent::plugins::plugin_adapter::register_plugins_into(&mut base, app, &cfg.plugin_tools);
    // Skill 随包工具（台账 D1 第三步）：绑定的 Skill 包内 tools.json 声明的工具
    // 注册为 skill__{identifier}__{slug}——与插件同规则，allow_sandbox=1 才注册
    // （脚本执行前置条件）；无 tools.json 的纯知识包零影响。
    if cfg.allow_sandbox {
        crate::agent::plugins::skill_tools::register_skill_tools(&mut base, app, &cfg.skill_tools);
    }
    // 服务器托管（Host）：绑定非空时注册 host__* 工具族（12 个，HostAuthz 独立授权域）。
    crate::host::register_host_tools(&mut base, app, Arc::new(cfg.server_bindings.clone()));
    // M1-1 副作用档位对账：逐工具比"声明的档位"与"现行审批闸的实际判定"。
    // 二者不等 = M1-2 把判据换成"模式 × 档位"后行为会变的那批工具——迁移清单由代码生成，
    // 不靠笔记（笔记会像旧词表一样越长越多且互相矛盾）。
    let audit = base.effect_audit();
    let diverging: Vec<String> = audit
        .iter()
        .filter(|r| r.diverges())
        .map(|r| format!("{}({}→应为{:?})", r.tool, r.effect.as_str(), r.declared))
        .collect();
    tracing::debug!(
        "[agent] 工具面档位对账：总数={} 待声明(按最严)={} 与现行审批闸不一致={:?}",
        audit.len(),
        audit.iter().filter(|r| r.effect == crate::agent::engine::tools::ToolEffect::Unknown).count(),
        diverging,
    );
    base
}



/* ----------------------------- 工具辅助 ----------------------------- */




/// 从消息对象提取文本（llm.rs 与 tool_round.rs 共用）。
/// 提取响应字段的规范化文本：字符串直接用；OpenAI 多模态数组（[{type:"text",text:...}]）拼接全部 text；
/// 对象壳（{content:...}/{text:...}）取内部文本。解决 gemma4 网关 content/reasoning 非标准形态解析为空。
pub(crate) fn extract_message_text(v: Option<&Value>) -> String {
    let Some(v) = v else {
        return String::new();
    };
    if let Some(s) = v.as_str() {
        return s.to_string();
    }
    if let Some(arr) = v.as_array() {
        return arr
            .iter()
            .filter_map(|p| {
                p.get("text")
                    .and_then(|t| t.as_str())
                    .or_else(|| p.get("content").and_then(|t| t.as_str()))
            })
            .collect::<Vec<_>>()
            .join("");
    }
    if let Some(obj) = v.as_object() {
        for key in ["content", "text", "summary"] {
            if let Some(s) = obj.get(key).and_then(|t| t.as_str()) {
                return s.to_string();
            }
        }
    }
    String::new()
}

/// 描述 JSON 值形态（诊断日志用）：类型 + 文本长度 / 键名。
pub(crate) fn describe_value_shape(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::String(s) => format!("string({}字符)", s.chars().count()),
        Value::Array(a) => format!("array({}项)", a.len()),
        Value::Object(o) => format!("object(keys={:?})", o.keys().collect::<Vec<_>>()),
        other => format!("其他={other}"),
    }
}

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 递归生成安全日志视图：保留请求结构，但不输出密钥、鉴权信息或图片 base64。
pub(crate) fn sanitize_for_log(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (key, child) in map {
                let normalized = key.to_ascii_lowercase().replace('-', "_");
                let sensitive = matches!(
                    normalized.as_str(),
                    "api_key"
                        | "apikey"
                        | "api_secret"
                        | "apisecret"
                        | "access_token"
                        | "accesstoken"
                        | "authorization"
                        | "cookie"
                        | "client_secret"
                        | "clientsecret"
                ) || normalized == "token"
                    || normalized.ends_with("_secret")
                    || normalized.ends_with("_token")
                    || normalized == "data_url"
                    || normalized == "dataurl"
                    || normalized == "image_url"
                    || child
                        .as_str()
                        .map(|s| s.starts_with("data:image/") || s.len() > 20000)
                        .unwrap_or(false);
                if sensitive {
                    let size = child
                        .as_str()
                        .map(|s| s.chars().count())
                        .unwrap_or_else(|| child.to_string().chars().count());
                    out.insert(key.clone(), json!(format!("<已脱敏，原长度{}字符>", size)));
                } else {
                    out.insert(key.clone(), sanitize_for_log(child));
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(sanitize_for_log).collect()),
        other => other.clone(),
    }
}

/// 日志截断：超长内容截取前 `max` 个字符并附原始长度（避免大段工具结果刷屏）。
pub(crate) fn clip(s: &str, max: usize) -> String {
    let total = s.chars().count();
    if total <= max {
        s.to_string()
    } else {
        format!("{}…(共{}字符)", s.chars().take(max).collect::<String>(), total)
    }
}

/// 用户可见正文截断：与 `clip` 不同，不带「…(共N字符)」注记——注记混进回复正文
/// 观感差且会随回填落库（2026-09-21 轮 9 实锤：assistant_answer 存的是 530 字
/// 带注记截断版）。仅用于面向用户的正文；日志/调试仍用 `clip`。
/// T2 活体检查的收尾闸门——**复合分支与简单对话分支共用同一个出处**。
///
/// 为什么两条分支都要调：配置面的承诺是"该工程下的每次运行收尾都会执行"。
/// 早先我只在复合分支后面挂了钩子，实测就出现"同一个工程，一次 failed、一次连
/// `agent_run_health` 都没有行"——因为那句"回答我"被判成 SIMPLE_CHAT 后在分支 A 直接 return 了。
/// 承诺兑现不了就得改文案，这里选补齐行为（漏跑一次检查正是台账说谎）。
///
/// 未声明检查的工程 `run_for_run` 返回 `None` ⇒ 一条命令都不跑、不改终态、不写库，
/// 对没配置的工程保持零行为变化。
async fn run_health_gate(app: &AppHandle, cfg: &AgentRuntimeConfig) {
    match crate::agent::engine::round_compactor::get_pool(app).await {
        Ok(pool) => {
            if let Some(report) = crate::agent::health::run_for_run(
                &pool,
                &events::current_run_id(),
                cfg.project_id.as_deref(),
                cfg.workspace.as_deref(),
            )
            .await
            {
                if !report.all_passed() {
                    events::mark_run_health_failed(report.detail.clone());
                    events::emit_status(app, &format!("⚠️ {}", report.detail));
                }
            }
        }
        Err(e) => tracing::warn!("[agent] health: 取池失败，本轮跳过活体检查：{e}"),
    }
}

pub(crate) fn clip_plain(s: &str, max: usize) -> String {
    let total = s.chars().count();
    if total <= max {
        s.to_string()
    } else {
        s.chars().take(max).collect::<String>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 20260919002 per-agent 锁语义：不同 Agent 互不阻塞；同一 Agent 互斥；
    /// RunningGuard Drop（含提前 return / panic 路径）后锁自动复位且回收状态束。
    #[test]
    fn run_lock_is_per_agent() {
        let rt = AgentRuntime::new();

        // A 抢到锁；B 是另一个 Agent，照样能抢到（旧全局锁下这里会 None）
        let (a, _ga) = rt.try_acquire_run_lock("agent-a").expect("A 首次抢锁应成功");
        let (b, _gb) = rt.try_acquire_run_lock("agent-b").expect("B 与 A 不同，应可并行抢锁");

        // 同一 Agent 重复抢锁失败（互斥）
        assert!(rt.try_acquire_run_lock("agent-a").is_none(), "A 已在跑，重复抢锁应被拒");

        // 状态束互不串台：各自独立的 cancel_flag
        a.cancel_flag.store(true, Ordering::SeqCst);
        assert!(a.cancel_flag.load(Ordering::SeqCst));
        assert!(!b.cancel_flag.load(Ordering::SeqCst), "B 的取消标志不应被 A 污染");

        // 显式路由：resolve 按 agent_id 精确找到
        assert!(rt.resolve_task_state(Some("agent-a")).is_ok());
        assert!(rt.resolve_task_state(Some("agent-c")).is_err());

        // drop A 的 guard：A 的锁复位 + 状态束回收；B 不受影响
        drop(_ga);
        assert!(rt.resolve_task_state(Some("agent-a")).is_err(), "A 的状态束应随 guard 回收");
        assert!(rt.resolve_task_state(Some("agent-b")).is_ok(), "B 不受影响");

        // A 可再次抢锁（新一轮任务）
        assert!(rt.try_acquire_run_lock("agent-a").is_some());
        drop(_gb);
    }

    /// 缺省路由：单任务在跑时不传 agent_id 也能路由（平滑兼容），多任务时必须显式传。
    #[test]
    fn resolve_task_state_defaults() {
        let rt = AgentRuntime::new();
        // 无任务：Err
        assert!(rt.resolve_task_state(None).is_err());

        let (_a, ga) = rt.try_acquire_run_lock("agent-a").expect("抢锁");
        // 唯一在跑：缺省路由成功
        assert!(rt.resolve_task_state(None).is_ok());

        let (_b, _gb) = rt.try_acquire_run_lock("agent-b").expect("B 并行");
        // 多任务在跑：缺省路由必须报错（歧义）
        match rt.resolve_task_state(None) {
            Err(msg) => assert!(msg.contains("agent_id"), "错误信息应提示指定 agent_id: {msg}"),
            Ok(_) => panic!("多任务缺省路由应报错"),
        }
        drop(ga);
        drop(_gb);
    }

    /// **T1 回归锚（2026-12-03）**：意图分类的任何字段都不得再流进 `run_mode`。
    ///
    /// 删掉的耦合长这样：`cfg.run_mode = if intent.requires_approval || intent.is_high_risk() {…}`
    /// ——判据来自模型自报文本 + 一张扫用户原话的关键词表，于是"安全收紧"取决于措辞。
    /// 现在的门禁只读两样东西：能力档位（`gate::decide`）与现场目标位置（`gate::escalate`），
    /// 二者看的都是动作。本测试是**源码级**的防线（源码扫描能挡"有人把那个 if 加回来"，
    /// 而行为级测试在这条链上需要 AppHandle，做不到单元化）。
    /// 允许保留的唯一 `cfg.run_mode =` 赋值是「只读规划档批准计划后升为受控执行」——
    /// 那是用户点头的结果，不是文本推断。
    #[test]
    fn intent_fields_never_write_run_mode() {
        // 只扫生产代码段：本测试自身的源码里就带着 "cfg.run_mode =" 与 "intent." 这两个字面量，
        // 全文扫会自己撞上自己（假红）。截到 #[cfg(test)] 之前，测的就是被测对象。
        let shipped = include_str!("runtime.rs").split("#[cfg(test)]").next().unwrap_or("");
        let offenders: Vec<&str> = shipped
            .lines()
            .filter(|l| l.contains("cfg.run_mode =") && l.contains("intent."))
            .collect();
        assert!(offenders.is_empty(), "意图字段又成了门禁输入：{offenders:?}");
        assert!(
            !shipped.contains("effective_mode"),
            "又出现了「意图 → 模式」的收紧中间量（T1 已删除该耦合，见本测试注释）"
        );
        // 正面确认：档位仍由配置决定，且 plan_only 批准后升 controlled 这条**用户点头**的路径还在
        // （它不是文本推断，删了它会让"批准计划"变成空承诺，见方案 §7.5 待确认 #2）。
        assert_eq!(
            shipped
                .lines()
                .filter(|l| l.contains("cfg.run_mode =") && l.contains("RunMode::Controlled"))
                .count(),
            2,
            "计划批准后的受控升级应正好两处（审批与修改各一处）；数量变了说明耦合回来了或升级丢了"
        );
    }

    /// T2 回归锚：**两条退出分支都必须过活体闸门**。
    /// 我只在复合分支后面挂钩子的那一版，简单对话的 run 完全跳过检查——
    /// 而配置面写的是"该工程下的每次运行收尾都会执行"，实测就是"同工程一次 failed、一次没跑"。
    /// 这条断言的意义：将来再加第三条提前 return 分支时，它会提醒补上（或提醒你改文案）。
    #[test]
    fn health_gate_runs_on_both_exit_branches() {
        let shipped = include_str!("runtime.rs").split("#[cfg(test)]").next().unwrap_or("");
        assert_eq!(
            shipped.matches("run_health_gate(app, &cfg).await").count(),
            2,
            "活体闸门应在「简单对话」与「复合任务」两条分支各调一次"
        );
        assert!(shipped.contains("async fn run_health_gate("), "闸门应只有一个出处，不要在分支里复制实现");
    }

    /// T5-a 回归锚（修 P2 的机检）：**每一条提前收尾都必须回填轮次材料**。
    ///
    /// 判据不是"取消分支里有那个调用"（那只看一处），而是反向扫：凡是在正常收尾段之前
    /// 就 `emit_task_done` / `emit_task_error` 的出口，其上方 14 行内必须出现
    /// `persist_aborted_round(`。将来任何人加第六条提前 return（新门禁、新失败分支），
    /// 这条会当场红——而漏掉的代价正是"续跑静默从空转录开始"，比不能续跑更坏。
    ///
    /// 与 `health_gate_runs_on_both_exit_branches` 同一手法：这条链要 AppHandle 才能跑行为测试，
    /// 源码扫描是唯一能挡"再加一个分支"的形状（沿用了本文件既有先例）。
    #[test]
    fn every_early_exit_backfills_round_context() {
        let shipped = include_str!("runtime.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap_or("");
        let lines: Vec<&str> = shipped.lines().collect();
        let mut checked = 0usize;
        let mut missing: Vec<String> = Vec::new();
        for (i, l) in lines.iter().enumerate() {
            let is_exit = l.contains("events::emit_task_done(app, plan_usage.0, plan_usage.1)")
                || (l.contains("events::emit_task_error(app,") && l.contains("打开实体图失败"));
            if !is_exit {
                continue;
            }
            checked += 1;
            let from = i.saturating_sub(14);
            if !lines[from..i].iter().any(|p| p.contains("persist_aborted_round(")) {
                missing.push(format!("L{}: {}", i + 1, l.trim()));
            }
        }
        assert!(checked >= 5, "应至少扫到 5 条提前收口出口，实到 {checked}（扫描模式本身失效了）");
        assert!(
            missing.is_empty(),
            "这些提前收尾出口没有回填轮次材料，续跑会从空转录开始：{missing:#?}"
        );
        // 流水线取消分支用的是累计 usage，不在上面的扫描模式里，单独钉一次；
        // 且必须带图——每步真实状态才是续跑的主要材料，只落一份计划等于没修 P2。
        assert!(
            shipped.contains("Self::persist_aborted_round(")
                && shipped.contains("Some((&graph, &session_id))"),
            "流水线取消分支必须以 Some(图) 调用回填（否则每步实况丢失，只剩一份计划）"
        );
        // 定义 1 处 + 调用 7 处（规划后被取消 / 门禁入口已置取消 / 计划被拒 /
        // 重新规划期间取消 / 等待期间点停止 / 打不开实体图 / 流水线取消）
        assert_eq!(
            shipped.matches("persist_aborted_round(").count(),
            8,
            "提前收尾回填的出处数量变了：新增分支要同步补调用并更新此数"
        );
    }

    /// T5-b 回归锚（真机 2026-12-04 第一版判据就栽在这里）：
    /// **插话状态的后台回写必须重注 run 作用域**，否则 `agent-run-guidance` 事件落进 `""` 桶，
    /// 库里有行、`agent_get_run_trace` 里却查不到——外部驱动读不到"这句到底投没投"。
    /// `tokio::spawn` 不继承 task_local 是 events.rs 里 F014 已经记过一次的老坑（见那条注释），
    /// 这次是我自己又踩了一遍，所以按行钉住而不是靠 review 记住。
    #[test]
    fn guidance_settles_reenter_the_run_scope() {
        let shipped = include_str!("runtime.rs").split("#[cfg(test)]").next().unwrap_or("");
        let lines: Vec<&str> = shipped.lines().collect();
        let mut checked = 0usize;
        for (i, l) in lines.iter().enumerate() {
            if !l.contains("guidance::settle_injects(") {
                continue;
            }
            checked += 1;
            let from = i.saturating_sub(8);
            assert!(
                lines[from..i].iter().any(|p| p.contains("with_run_id_scope(")),
                "L{} 的插话回写没有重注 run 作用域，事件会落进空 run 桶",
                i + 1,
            );
        }
        // 三处：起播残留清账 / 安全点投递 / 收尾未投递（守卫）
        assert_eq!(checked, 3, "插话回写的出处数量变了（应正好三处），扫描锚可能已失效");
    }

    /// T5-b：持续引导必须真的接进步骤上下文（只接 InjectHook 的那一版，插话随步骤一起结束）。
    #[test]
    fn carried_guidance_is_wired_into_the_pipeline() {
        let shipped = include_str!("runtime.rs").split("#[cfg(test)]").next().unwrap_or("");
        assert!(
            shipped.contains("let carried_guidance: Option<crate::agent::engine::pipeline::CarriedGuidance>"),
            "单 Agent 路径没有构造持续引导钩子"
        );
        assert!(
            shipped.contains("carried_guidance.as_ref(),\n        )\n        .await;")
                || shipped.contains("carried_guidance.as_ref(),"),
            "run_pipeline 没有收到持续引导参数"
        );
    }
}
