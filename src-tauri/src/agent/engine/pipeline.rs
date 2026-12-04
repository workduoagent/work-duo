//! 阶段三：流水线隔离执行链（Pipeline Execution / Micro-ReAct）。
//!
//! 彻底废弃全局大 ReAct 循环，由管道驱动器顺序调度原子子任务：
//! - 每个子任务拥有**完全独立的 messages**（0 历史包袱）；
//! - 子任务间仅靠「产物管道」（前序步骤的纯文本摘要）单向传递信息；
//! - 子任务内部几万字工具报文随作用域结束**物理销毁**，绝不流入下一环；
//! - 全局物理基建共享：同一工具注册表、同一 Micromamba 沙箱、同一 `.wd_mem` 工作区。
//!
//! 失败策略（用户确认）：子任务失败立即进入步骤级恢复挂起（RecoveryHub），由用户决定重试 / 跳过 / 接管；
//! 不再做自动重试循环——恢复决策权交还用户，避免无人值守下反复重跑同一失败步骤。
//!
//! 图驱动（见《单 Agent 统一实体图》）：pipeline 的运行时状态**唯一载体是 `KnowledgeGraph`**——
//! 旧的 `started` / `completed` / `guidance_map` / `retry_counts` 四个 HashMap 与 `outputs` 全部收编进图节点，
//! 调度从 `graph.topo_ready` 取就绪任务，产物写图（`add_produced_artifacts`），恢复改图节点状态。

use serde_json::json;
use serde_json::Value;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tauri::AppHandle;
use futures_util::future::join_all;

use crate::agent::hitl::approval::ApprovalManager;
use crate::agent::engine::context;
use crate::agent::events;
use crate::agent::engine::graph::KnowledgeGraph;
use crate::agent::hitl::recovery::RecoveryDecision;
use crate::agent::hitl::recovery::RecoveryHub;
use crate::agent::hitl::recovery::RecoveryRequest;
use crate::agent::engine::runtime;
use crate::agent::engine::tools::RunOutcome;
use crate::agent::engine::tools::StepSubmission;
use crate::agent::engine::tools::ToolContext;
use crate::agent::engine::tools::ToolRegistry;
use crate::agent::engine::tools::step_state;
use crate::agent::types::AgentRuntimeConfig;
use crate::agent::types::PlanSubTask;
use crate::agent::types::SubTaskOutput;

/// 微 ReAct 局部熔断：单个子任务「工具轮」上限（正常子任务 1~2 轮即可闭环）。
/// 注意：仅「调用了工具的轮」计入此预算；模型只发文本汇报的终态轮不计入，
/// 确保「产物已生成、但预算都花在工具上、没机会发汇报」的子任务不会被误判未闭环。
/// 2026-09-24 十六轮对照实验（S-J6，.workspace/.eval-results/2026-09-24-16iter/）后由 8 转正 16：
/// 16 预算下修复型任务 12 轮自然闭环、无侦察拖延、resolved 持平——基线放宽不劣化。
const MAX_SUBTASK_ITERATIONS: usize = 16;
/// 子任务内连续工具错误即时拦截阈值。
const MAX_SUBTASK_CONSECUTIVE_ERRORS: usize = 2;
/// 自动执行模式下同一批次内最大并发子任务数。
/// **已废弃**：单 Agent 已强制串行（max_parallel=1），保留常量仅作占位，避免引用点大规模改动。
/// 并行副作用（文件写入冲突 / 上下文黑域 / 恢复面板弹窗风暴 / 工具调用步骤归属错乱）在并行下无法根除，
/// 串行化后这些问题自然消失。
#[allow(dead_code)]
const MAX_PARALLEL_SUBTASKS: usize = 3;
/// 单步恢复次数上限（P1-5）：同一步骤进入步骤级恢复的次数超过该值后，自动跳过该步，
/// 以打破无人值守 / 同因持续失败场景下的「弹窗→处理→再失败」无限重试循环。
const MAX_TASK_RECOVERY_ATTEMPTS: usize = 3;

/// 微 ReAct 工具轮预算分级（Batch C，2026-09-23；2026-09-24 基线 8→16）：
/// - 基线 MAX_SUBTASK_ITERATIONS（16）：正常子任务 1~2 轮闭环，16 含 8 倍余量；
/// - **修复型加成**：带诊断回灌的轮次（guidance 非空）天然是「跑测试→读码→改码→再跑测试」
///   多轮循环，基线对其过紧——L2 C-H1 实测：跨文件修复 8 轮只够侦察+建骨架，修复没动手。
/// - 全部 env 可调（WD_SUBTASK_MAX_ITERATIONS / WD_SUBTASK_REPAIR_EXTRA_ITERATIONS，App 启动读取）。
fn subtask_iteration_budget(repair: bool) -> usize {
    let base = std::env::var("WD_SUBTASK_MAX_ITERATIONS")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(MAX_SUBTASK_ITERATIONS);
    if repair {
        let extra = std::env::var("WD_SUBTASK_REPAIR_EXTRA_ITERATIONS")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .unwrap_or(8);
        base + extra
    } else {
        base
    }
}

/// 修复类任务信号（P-5，2026-09-24）：子任务标题/描述命中修复语义关键词。
/// 用于熔断强制总结的让位判定——修复类任务零写入即被「暂定完成」收尾毫无依据
/// （S-J6 实测：13 次调用全读零写即 done）。误伤面：检索类标题偶含关键词时
/// 多走一轮修复重试，终态仍由客观校验/熔断裁决，结果不会错。
fn looks_like_repair_task(task: &PlanSubTask) -> bool {
    const KEYWORDS: [&str; 10] = [
        "修复", "fix", "bug", "报错", "error", "cve", "缺陷", "patch", "调试", "crash",
    ];
    let hay = format!("{} {}", task.title, task.description).to_lowercase();
    KEYWORDS.iter().any(|k| hay.contains(k))
}

/// 本步客观校验（M1-A 的**证据来源**）。
///
/// 与 `native__submit_step_result` 的分工：本函数只回答「这个终态有多少客观 backing」
/// （`verified` / `evidence`），不回答「这一步算不算结束」——那是提交槽的事。
/// 三处收口（提交收口 / 文本收口 / 超轮熔断）共用本函数：原先三段各自复制了一份
/// `actual_written` 与 `combined_outputs` 组装代码，「图驱动兜底」和「会话累积合并」
/// 两个补丁只能逐个分支打，改一处漏两处。
fn verify_step(
    task: &PlanSubTask,
    workspace: Option<&std::path::Path>,
    changed_files: &[String],
    tool_outputs: &[RunOutcome],
    session_tool_outputs: &Arc<Mutex<Vec<RunOutcome>>>,
) -> crate::agent::engine::verifier::VerificationResult {
    // 图驱动兜底：把本步实际写出的路径作为「真实产物」传入校验器，使 planner 把 target
    // 瞎填成占位名（如 generated_code_content）时仍以模型实际落盘的文件通过客观校验。
    let actual_written: Vec<std::path::PathBuf> = changed_files
        .iter()
        .filter_map(|p| {
            let pb = std::path::Path::new(p.trim());
            if pb.is_absolute() {
                Some(pb.to_path_buf())
            } else {
                workspace.map(|w| w.join(pb))
            }
        })
        .collect();
    // 合并会话累积输出：更早步骤已跑出的通过证据（退出码/输出）可被本步复用，
    // 避免后续「运行测试」步骤因自身输出为空被误判未闭环。
    let mut combined_outputs: Vec<RunOutcome> = tool_outputs.to_vec();
    if let Ok(prev) = session_tool_outputs.lock() {
        for o in prev.iter() {
            if !combined_outputs.contains(o) {
                combined_outputs.push(o.clone());
            }
        }
    }
    crate::agent::engine::verifier::verify_task(task, workspace, &actual_written, &combined_outputs)
}

/// 「没提交终态」时回灌给模型的催提交话术（M1-A，仅催一次）。
///
/// 为什么不催就直接判未闭环：那会把 M1 之前能正常文本收口的大批任务推进恢复链路
/// （诊断重试 + 恢复面板），白烧预算——2026-09-18 实锤过单次任务烧掉 210 万 input tokens。
/// 催一次是成本最低、又守住「终态由模型自己提交」这条契约的做法；仍不提交才打折记账。
const SUBMIT_NUDGE: &str = "【系统】本步骤尚未结束：你只发了正文，没有调用 `native__submit_step_result`。\
流水线认定本步结束的唯一途径是那次工具调用，正文不算。\
请立刻调用它提交本步终态——done 须带 evidence（产出文件完整路径 / 命令退出码 / 测试结果），\
确实做不成或需要用户补充就提交 failed / blocked 并写明原因。若产物确已就绪，直接提交，不要重复执行任务。";

/// 仍未提交时写进台账的降级原因（`decide_terminal` 据此把整轮记成 `partial`）。
/// `pub(crate)` 是给 run.rs 的回归测试用的：那里断言"同一轮，唯一差别是有没有提交"必须
/// 用同一条原因串，不许测试自己再抄一份字面量。
pub(crate) const UNSUBMITTED_NOTE: &str = "未提交步骤终态（native__submit_step_result），本步按产物客观校验打折收口";

/// 催提交次数上限：1 次。再多就是和模型拉扯，成本进恢复链路更划算。
const MAX_SUBMIT_NUDGES: usize = 1;

/// 取走本步的终态提交（M1-A）。锁中毒时按「没有提交」处理：宁可走催提交/打折路径，
/// 也不要在账本上凭空造一个模型没提交过的终态。
fn drain_submit(
    slot: &Arc<Mutex<Option<StepSubmission>>>,
) -> Option<StepSubmission> {
    slot.lock().ok().and_then(|mut g| g.take())
}

/// S2（§4.11）：InjectMailbox 安全点钩子——工具轮边界调用一次，返回待注入的 user 消息文本
/// （小分队编排器构造；DB/事件回写在钩子闭包内异步完成，本模块只负责注入不感知信箱）。
pub type InjectHook = std::sync::Arc<dyn Fn() -> Vec<String> + Send + Sync>;

/// T5-b：后续步骤的**持续引导**。返回要拼进步骤 user 消息的整块文本（无引导时 None）。
///
/// 与 `InjectHook` 成对，管的是两件事：
///  - `InjectHook`：这句话当场说给**正在跑的这一步**（工具轮边界注入）；
///  - 本钩子：这句话从**下一步骤起仍然算数**。
/// 必须分开是因为每个步骤是独立的微 ReAct 上下文（`run_subtask` 崭新的 messages），
/// 只做前者会让"运行中补的一句"随那一步一起结束（真机 2026-12-04 实测：插话落在步骤 1，
/// 步骤 2 照原计划写完了 TWO）。小分队侧不需要它——那边的插话本来就按成员/任务定向。
pub type CarriedGuidance = std::sync::Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// 流水线执行结果。
pub struct PipelineResult {
    pub final_text: String,
    pub usage: (u64, u64),
    #[allow(dead_code)]
    pub success: bool,
    /// 是否被用户中途取消（cancel_agent_task 触发）：取消时流水线提前整体收尾，
    /// run_task 据此跳过正常 round 持久化并推送取消提示。
    pub cancelled: bool,
    /// 取消来源说明（问题 1 修复）：`None`=用户主动点击停止（文案「任务已被用户取消」）；
    /// `Some(reason)`=系统自动取消（当前仅无人值守恢复超时一种来源），run_task 据此分流文案，
    /// 避免 schedule/api 模式下把超时自动取消误报成「用户取消」。
    pub cancel_reason: Option<String>,
    /// 各成功步骤的模型 summary（M0 forced_memory_settle 输入增强）：final_text 面向用户
    /// 只保留「已生成/更新 X」模板行（去 AI 味），产物型步骤的 summary 不进 final_text——
    /// 提炼器若只读 final_text 会无米下锅。此处保留原文供记忆提炼使用。
    pub step_summaries: Vec<String>,
    /// 本轮写入 `.wd_mem/` 的文件（路径, 内容 clip 1200）（2026-09-18 实测补料）：
    /// 模型常把「长期约定」写进 .wd_mem 文件而不调 anchor_memory，提炼器只看 summary
    /// 时完全看不到这些内容（实测 step summary 仅「本步骤完成。」→ 误判无可沉淀）。
    /// 把文件内容带给提炼器，使 forced 模式能从文件内容提炼记忆宫殿条目。
    pub wd_mem_notes: Vec<(String, String)>,
}

/// DAG 拓扑调度图中全部原子子任务（#10）。
///
/// 依据 `depends_on` 做拓扑就绪判定（`graph.topo_ready`）：某步骤仅在其全部前置步骤成功后进入 READY；
/// 步骤按拓扑就绪顺序逐个串行执行（`max_parallel=1`，`join_all` 中仅一个 future）。
/// 子任务失败经自动重试（MAX_SUBTASK_RETRIES）后仍不闭环 → 步骤级恢复挂起（#8）。
///
/// 图驱动：所有运行时状态存于 `graph`（任务节点 status / guidance / retryCount / summary），
/// 不再使用 `started` / `completed` / `guidance_map` / `retry_counts` HashMap。

/// 构建技能指引段：把已绑定技能的工作流说明注入子任务 user 消息，
/// 替代「模型调用 skill__xxx 工具拿指引再干活」的反模式（每个子任务省 1~2 轮 LLM 调用）。
/// 多技能仅注入 name + description 摘要（全文靠模型按需 read_file）；整体控制在 2000 字符内截断。
/// 全局交互准则：注入到每个子任务的 system_prompt 最前面（与具体技能/人格无关，
/// 对所有智能体、所有任务统一生效）。核心一条：任务核心目标完成后，不要把「后续推荐」
/// 包装成需要用户即时选择的弹窗——那属于多此一举；推荐应作为要点写进最终回复文本。
/// `native__ask_user_choice` 仅保留给「任务进行中、意图确实不明确、必须用户拍板才能继续」的歧义分支。
const GLOBAL_AGENT_RULES: &str = "【交互准则 · 全局】\n\
- 当用户的核心任务目标已经完成后，不要调用 `native__ask_user_choice` 来征求后续方向或建议；\
把可选的后续方向作为简短要点写在你的【最终回复】文本里即可（用户看完自行决定是否开启新任务）。\n\
- `native__ask_user_choice` 仅用于「任务进行中、意图确实不明确、且必须用户拍板才能继续推进」的情形（如多分支取舍）。\n\
- 不要把「推荐方案 / 后续建议」包装成需要用户即时选择的弹窗。\n\
- 思考过程（reasoning/思考链）一律用**简体中文**书写（用户会在界面直接阅读思考流，英文思考不可接受）；\
最终回复同样使用简体中文。\n\
【本机环境约束 · 所有智能体一律生效】\n\
- 运行 Python 一律走 `native__run_python_sandbox`（micromamba 沙箱/sidecar 环境）；\
严禁用 `native__execute_command` 执行系统 python/python3，也不要用 `where python`、`python --version` 探测本机 Python。\n\
- 严禁用 winget / choco / brew / apt / pip 安装系统级 Python 或任何系统软件——\
这会污染用户本机环境；沙箱内缺库交给运行时自动安装。\
（B02 起命中改机器状态的命令会被留痕进运行档案，但约束不是靠留痕执行的。）\n\
- 同理 Node/Bun 走 `native__run_node_sandbox`，不要执行系统 node/bun，不要 `npm install -g`。\
注意：未开启沙箱权限（allow_sandbox=false）的智能体拿不到沙箱工具，本约束仍然生效——\
此时与 Python/Node 相关的任务应说明限制并请用户处理，而不是绕道系统命令。";

fn build_skill_guidance(skills: &[crate::agent::plugins::skill_adapter::SkillToolWrapper]) -> String {
    if skills.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "【可用技能指引】\n若任务涉及以下领域，请严格遵循对应技能的工作流直接执行，不要调用任何 skill__ 前缀的工具：\n",
    );
    const BUDGET: usize = 2000;
    for s in skills {
        out.push_str(&format!("\n### 技能：{}\n{}\n", s.skill_name, s.skill_description));
    }
    // 单个技能时附 SKILL.md 全文（截断到预算余量），多技能仅保留摘要，避免 prompt 膨胀。
    if skills.len() == 1 {
        let md = &skills[0].skill_markdown;
        if !md.trim().is_empty() {
            let used = out.chars().count();
            if used < BUDGET {
                let remaining = BUDGET - used;
                let snippet: String = md.chars().take(remaining).collect();
                out.push_str(&format!("\n---\n{}\n", snippet));
            }
        }
    }
    if out.chars().count() > BUDGET {
        out = out.chars().take(BUDGET).collect();
    }
    out
}

/// F014：批内节点预处理。task_to_plan 为 None 的节点（图数据异常 / 非任务节点混入
/// 就绪队列）自动置 skipped——行为对齐用户 Skip（放行后续依赖、不计入成功闭环），
/// 替代原 `expect("task node 必存在")` panic：panic 会 unwind 出 spawn 任务，击穿
/// finalize/emit/end_time 写入，前端整轮"进行中"直到重启。返回（节点 id, 计划）对，
/// 顺序即 join_all 结果顺序（供下标对齐）。
fn prepare_batch(graph: &mut KnowledgeGraph, batch: &[String]) -> Vec<(String, PlanSubTask)> {
    let mut pairs = Vec::with_capacity(batch.len());
    for id in batch {
        match graph.task_to_plan(id) {
            Some(pst) => {
                graph.set_task_status(id, "running");
                graph.update_node(id, json!({ "startedAt": now_ms() }));
                pairs.push((id.clone(), pst));
            }
            None => {
                tracing::warn!("[pipeline] 批内节点 {id} 非任务节点（图数据异常），自动跳过（F014）");
                graph.update_node(
                    id,
                    json!({ "status": "skipped", "summary": "（自动跳过：节点数据异常，非任务节点）" }),
                );
            }
        }
    }
    pairs
}

#[tracing::instrument(skip_all)]
pub async fn run_pipeline(
    app: &AppHandle,
    cfg: &AgentRuntimeConfig,
    registry: &ToolRegistry,
    ctx: &ToolContext,
    approval: &ApprovalManager,
    graph: &mut KnowledgeGraph,
    session_id: &str,
    cancel: &Arc<AtomicBool>,
    recovery: &Arc<RecoveryHub>,
    // P2-3 模式感知恢复：无人值守模式（schedule/api）下，子任务恢复等待超时后自动取消整条流水线，
    // 防止无人值守死锁；手动模式（manual）恒为 false，恢复等待保持永久阻塞（行为完全不变）。
    unattended: bool,
    // S2（§4.11）InjectMailbox 安全点钩子：小分队成员执行时由编排器传入——每个工具轮边界
    // 调用一次，返回要注入的 user 消息文本（已含稳定指令包装）；单 Agent 路径传 None 行为不变。
    inject_hook: Option<&InjectHook>,
    // T5-b：运行中插话的持续引导（见 `CarriedGuidance`）。单 Agent 路径由 runtime.rs 传入，
    // 小分队传 None（那边按成员定向，没有"接下来每一步"这个概念）。
    carried_guidance: Option<&CarriedGuidance>,
) -> PipelineResult {
    // B01·F-T6-03/11：一次运行一份文件内容缓存——勘查步读过的全文，实现步再读时
    // 从缓存取（免磁盘 IO）；「本步骤内重复读」由 step_reads + 免预算轮机制兜住。
    // 简单聊天等非 pipeline 路径不经此处，行为不变。
    let mut pipeline_ctx = ctx.clone();
    pipeline_ctx.read_cache =
        Some(std::sync::Arc::new(crate::agent::engine::native::ReadCache::new()));
    // B03·F-T6-08：一次运行一份「用户已拒绝」集合（键 = (tool_name, target)）。
    // run 级生命周期：用户拒绝只在这次任务里有效，下次任务重新问——
    // 这不是 M1-3③ 撤掉的"记住授权"的回来（那是按信号放行，这是按目标拦住）。
    pipeline_ctx.refused_targets = std::sync::Arc::new(std::sync::Mutex::new(
        std::collections::HashSet::new(),
    ));
    let ctx = &pipeline_ctx;
    // D' 产物回滚（2026-09-24）：run 前对工作空间业务文件做快照（尽力而为，失败仅告警）。
    // 回滚入口：MCP `agent:snapshot_list` / `agent:snapshot_rollback`；
    // T3 起另加**运行内入口**——把这份快照绑到当前 run 上，运行记录才有"回退到这次之前"。
    if let Some(ws) = &ctx.workspace {
        match crate::ws_snapshot::snapshot_workspace(app, &ctx.agent_id, ws) {
            Ok(p) => {
                let stamp = crate::ws_snapshot::stamp_of(&p);
                let (files, bytes) = crate::ws_snapshot::snapshot_stats(&p);
                tracing::info!(
                    "[agent] 工作空间快照完成：{}（{files} 个文件 / {bytes} 字节）",
                    p.display()
                );
                crate::agent::run::record_snapshot(
                    app,
                    &events::current_run_id(),
                    &stamp,
                    files,
                    bytes,
                )
                .await;
            }
            Err(e) => tracing::warn!("[agent] 工作空间快照失败（不阻塞任务）：{e}"),
        }
    }
    // 步数只统计「本轮」任务：二次规划会把上一轮节点置 obsolete（已被取代），
    // 不计入本轮步数，否则同会话多轮会显示「步骤 1/N（N 含历史）」且回复聚合所有历史步骤。
    let total = graph
        .session_tasks(session_id)
        .iter()
        .filter(|n| {
            let s = n.props.get("status").and_then(|v| v.as_str()).unwrap_or("");
            s != "obsolete"
        })
        .count();
    let mut total_usage: (u64, u64) = (0, 0);
    // 本轮写入 .wd_mem/ 的文件内容（路径, 内容 clip 1200）——记忆提炼补料（成功分支收集）。
    let mut wd_mem_notes: Vec<(String, String)> = Vec::new();
    // B01·F-T6-04/05：本运行全部步骤的改动文件（去重），主循环结束后做零交付判定。
    let mut all_changed_files: Vec<String> = Vec::new();

    // 跨步骤累积工具输出流：本会话所有子任务运行类工具（沙箱 pytest 等）的 stdout 聚合。
    // 用于「运行测试」类步骤的客观校验——当模型把测试运行合并进更早的文件创建步骤时，
    // 后续「运行单元测试」步骤自身的工具输出为空，但仍应以会话内已有的「passed」证据判定闭环，
    // 避免误判「未闭环」→ 自动重试 → 最终标 skipped 的假失败（见 #20260914016）。
    let session_tool_outputs: Arc<Mutex<Vec<RunOutcome>>> = Arc::new(Mutex::new(Vec::new()));

    // 单 Agent 强制串行（问题修复）：同一时刻仅执行一个子任务，消除多步并行导致的
    // 文件写入冲突、上下文黑域、恢复面板弹窗风暴、工具调用步骤归属错乱等问题。
    // 不再按 auto_tool_exec_mode 区分并行度（MAX_PARALLEL_SUBTASKS 已废弃，仅保留常量占位）。
    let max_parallel: usize = 1;

    // P2-1 滚动摘要注入：流水线开始一次性读取会话背景（只读一次，不每子任务各查一遍 DB），
    // 作为可选背景段注入每个子任务的 user 消息；session_id 为 None（squad 成员路径）时返回 None。
    let background = match context::load_session_background(app, cfg).await {
        Some(b) if !b.trim().is_empty() => b,
        _ => String::new(),
    };

    loop {
        if cancel.load(Ordering::SeqCst) {
            return PipelineResult {
                final_text: "任务已被用户取消。".to_string(),
                usage: total_usage,
                success: false,
                cancelled: true,
                cancel_reason: None,
                step_summaries: Vec::new(),
                wd_mem_notes: Vec::new(),
            };
        }
        // 拓扑就绪：status=pending 且全部 depends_on 源节点 status ∈ {completed, skipped}。
        let ready = graph.topo_ready(session_id);
        if ready.is_empty() {
            // 全完成 → 退出；否则存在死锁（循环依赖 / 引用了不存在的步骤）。
            if graph.session_all_completed(session_id) {
                break;
            }
            let stuck = graph
                .session_tasks(session_id)
                .iter()
                .filter(|n| {
                    let s = n.props.get("status").and_then(|v| v.as_str()).unwrap_or("");
                    // obsolete 是二次规划/分支重跑产生的「已被取代」终态，不算受阻步骤，
                    // 否则会把上一轮被取代的节点误报为死锁（与 graph.rs::session_all_completed 一致）。
                    s != "completed" && s != "skipped" && s != "obsolete"
                })
                .map(|n| {
                    format!(
                        "{}「{}」(status={})",
                        n.props.get("step").and_then(|v| v.as_u64()).unwrap_or(0),
                        n.props.get("title").and_then(|v| v.as_str()).unwrap_or(""),
                        n.props.get("status").and_then(|v| v.as_str()).unwrap_or("")
                    )
                })
                .collect::<Vec<_>>()
                .join("、");
            let report = format!(
                "任务存在无法解决的步骤依赖（疑似循环依赖或引用了不存在的步骤），受阻步骤：{}",
                stuck,
            );
            tracing::error!("[agent] pipeline: 依赖死锁，中止：{}", report);
            return PipelineResult {
                final_text: report,
                usage: total_usage,
                success: false,
                cancelled: false,
                cancel_reason: None,
                step_summaries: Vec::new(),
                wd_mem_notes: Vec::new(),
            };
        }
        // 串行：本批仅取 1 个（max_parallel=1），其余下轮（依赖解除后）再拾起。
        let batch: Vec<String> = ready.into_iter().take(max_parallel).collect();
        // F014：批内预处理——非任务节点（图数据异常）自动置 skipped（行为对齐用户 Skip：
        // 放行后续依赖、不计入成功闭环），替代 expect panic——panic 会击穿整个 run 的
        // 终态写入（finalize/emit/end_time 全跳过，前端整轮"进行中"直到重启）。
        let batch_pairs = prepare_batch(graph, &batch);
        let batch_ids: Vec<String> = batch_pairs.iter().map(|(id, _)| id.clone()).collect();
        // 标记 running（已在 prepare_batch 内完成）+ 推送 step_started
        for (id, _) in &batch_pairs {
            let (step, title) = node_step_title(graph, id);
            events::emit_step_started(app, step, total, &title);
        }
        // 并发执行本批（join_all 在同一任务内并发轮询，复用共享工具注册表/沙箱/工作区）。
        // 单 Agent 路径下 join_all 并发但图变更在 join_all 之后统一在主循环串行处理，无需锁。
        let futures = batch_ids
            .iter()
            .zip(batch_pairs.into_iter().map(|(_, pst)| pst))
            .map(|(id, pst)| {
                let tc = graph.task_context(id);
            let prior = if tc.prior_summary.trim().is_empty() {
                "(无，你是第一个步骤)".to_string()
            } else {
                tc.prior_summary.clone()
            };
            run_subtask(
                app,
                cfg,
                registry,
                ctx,
                approval,
                pst,
                total,
                prior,
                cancel,
                tc.guidance.clone(),
                &background,
                &session_tool_outputs,
                inject_hook,
                carried_guidance,
            )
        });
        let results = join_all(futures).await;

        // 先累加用量，再按结果分类（成功→completed；失败→failed 待恢复）。
        let mut failures: Vec<(usize, SubTaskOutput)> = Vec::new();
        for (i, (out, usage)) in results.into_iter().enumerate() {
            total_usage.0 += usage.0;
            total_usage.1 += usage.1;
            events::emit_token_update(app, total_usage.0, total_usage.1);
            // B01·F-T6-04/05：全量收集本运行的改动文件（成功/失败步都算——写了一半也是写了），
            // 主循环结束后做零交付判定。
            for f in out.changed_files.as_deref().unwrap_or(&[]) {
                if !all_changed_files.contains(f) {
                    all_changed_files.push(f.clone());
                }
            }
            // T5-c（修 P6 的前半边）：这一步的逐条消息落进**运行档案**（`agent_run_trace`），
            // 落点刻意不是 `raw_messages_json`——那一列会被 `build_request_messages` 原样展开
            // 回下一轮 prompt（K3-4 #6 实测过代价），塞进 8 个步骤的全量工具报文等于把
            // T4-a 刚稳住的跨轮前缀重新吹散。放在 cancelled 分支之前：被取消的那一步
            // 恰恰是最需要"当时说到哪儿"的一步。
            if !out.transcript.is_empty() {
                let (t_step, t_title) = {
                    let (s, t) = node_step_title(graph, &batch_ids[i]);
                    (s, t)
                };
                events::push_event(
                    "agent-subtask-transcript",
                    &json!({
                        "step": t_step,
                        "title": t_title,
                        "count": out.transcript.len(),
                        "messages": out.transcript,
                        "chars": out.transcript.iter().map(|m| m.to_string().chars().count()).sum::<usize>(),
                    }),
                );
            }
            if out.cancelled {
                return PipelineResult {
                    final_text: "任务已被用户取消。".to_string(),
                    usage: total_usage,
                    success: false,
                    cancelled: true,
                    cancel_reason: None,
                    step_summaries: Vec::new(),
                    wd_mem_notes: Vec::new(),
                };
            }
            let task_node_id = &batch_ids[i];
            let (step, title) = node_step_title(graph, task_node_id);
            // M1-A「没提交 = 未完成」：终态不是模型经 `native__submit_step_result` 提交来的
            // （文本自报收口 / 超轮熔断兜底），账本就不许记"干成了"。降级原因经
            // `decide_terminal` 落到 `partial` + `completed_with_skips`，与跳过同一条通道。
            if out.success && !out.submitted {
                events::mark_run_degraded(format!("步骤 {step}「{title}」{UNSUBMITTED_NOTE}"));
            }
            if out.success {
                // B01·F-T6-04：只读勘查步显式落图（画布与聚合可区分），不计交付。
                let read_only_step = graph
                    .task_to_plan(task_node_id)
                    .map(|p| p.read_only)
                    .unwrap_or(false);
                graph.update_node(
                    task_node_id,
                    json!({
                        "status": "completed",
                        "readOnly": read_only_step,
                        "summary": out.summary,
                        "verified": out.verified,
                        "evidence": out.evidence,
                        "tokenInput": usage.0,
                        "tokenOutput": usage.1,
                        "completedAt": now_ms(),
                    }),
                );
                // 成功闭环：本步工具实际写出的文件写图（FileRef 节点 + Wrote 边），先于 Produced 以便去冗余判断。
                // 作为图驱动约束的权威产出来源（与 register_artifacts 从 summary 抽取互补）。
                // 只读勘查步也照写 Wrote 边——那是事实记录（它动过 .wd_mem/recon.md），但不算交付。
                graph.add_wrote_files(
                    task_node_id,
                    out.changed_files.as_deref().unwrap_or(&[]),
                    cfg.workspace.as_deref().map(std::path::Path::new),
                );
                // 成功闭环：产物写图（ArtifactNode + Produced 边，画廊产物）；已是 FileRef 的代码/数据文件
                // 在上方已登记 Wrote 边，此处跳过 Produced 边（去冗余，避免同一文件双节点）。
                // B01·F-T6-04：只读勘查步不进产物登记（勘查不产出交付物，"写了个文档"不是交付）。
                if !read_only_step {
                    graph.add_produced_artifacts(
                        task_node_id,
                        &out.artifacts,
                        cfg.workspace.as_deref().map(std::path::Path::new),
                    );
                }
                // 成功闭环：本步工具实际读取的文件写图（FileRef 节点 + Read 边），
                // 记录「哪一步读了哪些文件」（阶段二图驱动，供 native__query_graph 检索）。
                if let Some(rf) = &out.read_files {
                    if !rf.is_empty() {
                        graph.add_read_files(
                            task_node_id,
                            rf,
                            cfg.workspace.as_deref().map(std::path::Path::new),
                        );
                    }
                }
                // 收集本轮写入 .wd_mem/ 的文件内容（clip 1200）供记忆提炼补料——
                // 模型常把长期约定写进 wd_mem 文件而不调 anchor_memory，提炼器只看
                // summary 时完全看不到这些内容（2026-09-18 实测 step summary 仅「本步骤完成。」）。
                if let Some(cf) = &out.changed_files {
                    for f in cf {
                        if f.replace('\\', "/").contains(".wd_mem/") && wd_mem_notes.len() < 8 {
                            let abs = cfg
                                .workspace
                                .as_deref()
                                .map(|w| std::path::Path::new(w).join(f))
                                .unwrap_or_else(|| std::path::PathBuf::from(f));
                            if let Ok(content) = std::fs::read_to_string(&abs) {
                                wd_mem_notes.push((
                                    f.clone(),
                                    runtime::clip(content.trim(), 1200),
                                ));
                            }
                        }
                    }
                }
                // 成功闭环：补发 step_finished(ok=true)。否则前端步骤状态停在 running，
                // 任务结束时会被 useAgentSession.finalizeStuckSteps 兜底误判为失败。
                events::emit_step_finished(app, step, total, &title, true, &out.summary, out.verified, &out.evidence, false);
            } else {
                // 失败：标记 failed（下一轮 topo_ready 不再拾起），并标记 failed 供 UI 高亮；
                // 恢复决策（Retry/Skip/Takeover）会把状态改回 pending/skipped。
                graph.set_task_status(task_node_id, "failed");
                graph.update_node(task_node_id, json!({ "summary": out.summary, "failureReason": out.summary }));
                events::emit_step_finished(app, step, total, &title, false, &out.summary, false, "", false);
                failures.push((i, out));
            }
        }

        // 本批有失败 → 逐个进入步骤级恢复（修复 P1-5：原先只取第一个失败步，
        // 其余失败步被静默重跑，同因失败时会形成「弹窗→处理→再失败」死循环）。
        // 现对批内每个失败步都呈现恢复决策（逐一弹窗，前端依次处理），并对单步恢复次数
        // 设上限，防止无人值守 / 同因持续失败场景下的无限重试循环。
        if !failures.is_empty() {
            // 全自动模式（计划审批=never）：步骤失败不弹恢复窗、不阻塞等待，
            // 直接自动跳过该步，保持「零人工打断」语义与计划审批一致。前端可见 skipped 状态。
            if cfg.plan_auto_approve_mode.as_str() == "never" {
                // 全自动模式（计划审批=never）：失败不弹恢复窗、不阻塞等待。
                // 改为「自动接管重试」——带诊断回灌让 Agent 自愈，累计达上限再自动跳过。
                // 这才是「零人工打断 + 真正全自动」：不烦用户，但会自己修（含沙箱 selfheal 装依赖）。
                for (i, out) in failures.into_iter() {
                    let task_node_id = batch_ids[i].clone();
                    let (step, title) = node_step_title(graph, &task_node_id);
                    let attempts = graph
                        .get_node(&task_node_id)
                        .and_then(|n| n.props.get("retryCount").and_then(|v| v.as_u64()))
                        .unwrap_or(0) as usize
                        + 1;
                    // 烧钱护栏（2026-09-18 审计）：同因失败检测——上次失败签名与本次一致，
                    // 说明重试后模型走了同样的老路（诊断回灌对同因无效），继续重试只是
                    // 成倍白烧 token。同因且已有过 1 次重试 → 直接跳过止损。
                    //
                    // T1③（2026-12-03）：签名换成**动作**，不再用散文。原实现取
                    // 「失败摘要去空白前 120 字符」，而摘要是模型自己写的中文句子：
                    // 同一个失败换个说法（"权限不足" vs "无法访问该目录"）就判成不同因
                    // ⇒ 止损失效、继续成倍重试烧钱；反过来两次无关失败只要措辞雷同
                    // 就会被判同因 ⇒ 该重试的直接被跳过。两个方向都错，而且错向哪边
                    // 取决于措辞——与 T1①② 是同一条病根。
                    // 现在优先用 `failed_command`：失败工具的真实入参（命令文本 / 脚本路径 /
                    // 序列化 args，见 `tool_round::tool_command`），与措辞无关。
                    // 仅在本轮没有任何工具失败（纯回答错、校验降级）时才退回摘要，并加
                    // `ans:` 前缀——让"文字相同的两次无工具失败"永远不会被当成"同一命令失败"。
                    // 已知不足（要多打穿一层字段，本轮不做）：退出码没进 `SubTaskOutput`，
                    // 所以"同一条命令但这次错在不同处"仍判同因。这个偏差是**偏保守**的
                    // （宁可早止损，不空烧），写在这里是为了下轮能看出来该补哪。
                    let last_sig = graph
                        .get_node(&task_node_id)
                        .and_then(|n| n.props.get("failSig").and_then(|v| v.as_str()))
                        .unwrap_or("")
                        .to_string();
                    let cur_sig = fail_sig(&out);
                    let same_cause = !last_sig.is_empty() && last_sig == cur_sig;
                    if (same_cause && attempts > 1) || attempts > MAX_TASK_RECOVERY_ATTEMPTS {
                        let reason = if same_cause {
                            "同因失败，重试无效，提前止损"
                        } else {
                            "自动重试达上限"
                        };
                        tracing::info!(
                            "[agent] pipeline: 全自动模式(never) 步骤 {}/{} 自动跳过（{reason}）",
                            step, total,
                        );
                        events::emit_status(app, &format!("步骤 {}/{}：全自动模式重试未闭环，自动跳过", step, total));
                        // 跳过 = 这一轮没干成，必须进降级名单（M1-A 同源判据）：过去只有手动
                        // 恢复分支的 Skip 记降级，全自动(never) 这两条自动跳过分支不记，
                        // 于是"每个步骤都被自动跳过"的任务在台账里仍是 succeeded/done。
                        // 无人值守驱动恰恰推荐 never，等于台账在最没人盯的时刻说谎。
                        events::mark_run_degraded(format!(
                            "步骤 {step}「{title}」自动重试未闭环（{reason}），已自动跳过，未真正完成"
                        ));
                        graph.update_node(
                            &task_node_id,
                            json!({ "status": "skipped", "summary": "（全自动模式：自动重试未闭环，自动跳过）".to_string() }),
                        );
                        events::emit_step_finished(app, step, total, &title, true, "（全自动模式自动跳过）", false, "（全自动模式自动跳过，未做客观校验）", true);
                    } else {
                        // guidance 裁剪：失败摘要可能携带长错误全文，重灌前截断（回灌只做方向引导，
                        // 不需要完整报错——完整报错模型上一轮已经看过）。
                        let guidance = format!(
                            "上次执行未闭环，失败原因如下，请基于该诊断自主修复后重试（不要重复同样的做法）：\n{}",
                            runtime::clip(out.summary.trim(), 800)
                        );
                        tracing::info!(
                            "[agent] pipeline: 全自动模式(never) 步骤 {}/{} 自动接管重试（带诊断回灌）",
                            step, total
                        );
                        events::emit_status(app, &format!("步骤 {}/{}：全自动模式自动重试（带诊断）", step, total));
                        graph.update_node(
                            &task_node_id,
                            json!({ "status": "retrying", "retryCount": attempts, "guidance": guidance, "failSig": cur_sig }),
                        );
                        // 自动重试也显式置 retrying，让画布闪「重试中」再翻 running（与手动重试一致）。
                        events::emit_step_retrying(app, step, total, &title);
                        events::emit_step_started(app, step, total, &title);
                    }
                }
                continue; // 回到主循环，置 retrying 的步会被 topo_ready 重新拾起自愈；达上限的步标记 skipped
            }
            for (i, out) in failures.into_iter() {
                let task_node_id = batch_ids[i].clone();
                let (step, title) = node_step_title(graph, &task_node_id);
                // 单步恢复次数上限：进入恢复块的累计次数。超过上限则自动跳过该步，
                // 打破可能的无限重试循环（用户仍能在前端看到「自动跳过」状态）。
                let attempts = graph
                    .get_node(&task_node_id)
                    .and_then(|n| n.props.get("retryCount").and_then(|v| v.as_u64()))
                    .unwrap_or(0) as usize
                    + 1;
                if attempts > MAX_TASK_RECOVERY_ATTEMPTS {
                    tracing::warn!(
                        "[agent] pipeline: 步骤 {}「{}」恢复次数已达上限 {}，自动跳过以打破重试循环",
                        step, title, MAX_TASK_RECOVERY_ATTEMPTS
                    );
                    events::emit_status(
                        app,
                        &format!(
                            "步骤 {}/{}：恢复次数已达上限 {}，自动跳过该步骤",
                            step, total, MAX_TASK_RECOVERY_ATTEMPTS
                        ),
                    );
                    graph.update_node(
                        &task_node_id,
                        json!({
                            "status": "skipped",
                            "summary": format!("（已达最大恢复次数 {}，自动跳过）", MAX_TASK_RECOVERY_ATTEMPTS),
                        }),
                    );
                    // 同上一条自动跳过分支：没干成就要在台账留痕，否则 succeeded/done 是假账。
                    events::mark_run_degraded(format!(
                        "步骤 {step}「{title}」恢复次数已达上限 {MAX_TASK_RECOVERY_ATTEMPTS}，自动跳过，未真正完成"
                    ));
                    events::emit_step_finished(app, step, total, &title, true, "（自动跳过：恢复次数达上限）", false, "（自动跳过，未做客观校验）", true);
                    continue;
                }
                // 接管面板工具栈快照（2b-2）：原生工具 + MCP 工具 + 技能 + 沙箱开关。
                let tool_stack = crate::agent::hitl::recovery::AgentToolStack {
                    native_tools: registry.tool_names(),
                    mcp_tools: cfg
                        .mcp_tools
                        .iter()
                        .map(|t| format!("{}.{}", t.mcp_id, t.tool_name))
                        .collect(),
                    skills: cfg.skill_tools.iter().map(|s| s.skill_name.clone()).collect(),
                    sandbox_enabled: cfg.allow_sandbox,
                };
                let req = RecoveryRequest {
                    step,
                    task_id: task_node_id.clone(),
                    title: title.clone(),
                    reason: out.summary.clone(),
                    summary: String::new(),
                    tier: crate::agent::hitl::recovery::classify_tier(attempts, out.risk_target).to_string(),
                    failed_command: out.failed_command.clone(),
                    changed_files: out.changed_files.clone(),
                    tool_stack: Some(tool_stack),
                };
                events::emit_recovery_needed(app, &req);
                // 提前克隆失败原因：下面 `recovery.request(req)` 会 move 走 `req`，
                // 而「继续并托管」自愈分支需要用到该原因回灌 guidance。
                let blocked_reason = req.reason.clone();
                recovery.request(req);
                // 进入恢复等待：节点置 blocked（琥珀「受阻待决策」），与终态 failed 区分；
                // 同时发 step_blocked 事件让画布实时翻态（仅靠 graph 落盘不会推前端）。
                graph.set_task_status(&task_node_id, "blocked");
                events::emit_step_blocked(app, step, total, &title, &out.summary);
                // P2-3 模式感知恢复：手动模式（unattended=false）保持永久阻塞等待用户决策，
                // 行为完全不变；无人值守模式（schedule/api）下若 120s 内无响应则自动取消整条流水线，
                // 避免无人值守下因恢复面板无人处理而卡死。超时包的是 `recovery.wait()`，非子任务执行。
                //
                // T5-a（修 P1）：恢复卡同样是"等人工点头"，手动这一支同样**没有超时上限**
                // （`RecoveryHub::WAIT_TIMEOUT` 在 wait 内部，900s）。经 `awaiting_decision`
                // 包住之后，无人值守那支被外层 120s 掐掉时守卫 Drop 兜底复原——
                // 那条路径没有显式 unpark，靠的正是 RAII，不是运气。
                let awaiting = crate::agent::run::AwaitingInfo::new(
                    "recovery",
                    format!(
                        "步骤 {step}/{total}「{}」恢复决策：{}",
                        runtime::clip(&title, 60),
                        runtime::clip(out.summary.trim(), 120)
                    ),
                );
                let decision = if unattended {
                    match tokio::time::timeout(
                        Duration::from_secs(120),
                        crate::agent::run::awaiting_decision(
                            app,
                            awaiting.clone(),
                            recovery.wait(cancel),
                        ),
                    )
                    .await
                    {
                        Ok(d) => d,
                        Err(_) => {
                            tracing::warn!(
                                "[agent] pipeline: 无人值守模式步骤 {}「{}」恢复等待超时（120s），自动取消整条流水线",
                                step, title
                            );
                            events::emit_status(
                                app,
                                &format!(
                                    "步骤 {}/{}：无人值守模式恢复超时，自动取消任务",
                                    step, total
                                ),
                            );
                            // 问题 2 修复：timeout drop 掉 wait() Future 时 pending 仍为 Some，
                            // 前端恢复面板不会自动收起。此处显式清挂起态，面板可正常收起。
                            recovery.reset();
                            return PipelineResult {
                                final_text: format!(
                                    "无人值守模式步骤 {}「{}」恢复等待超时，已自动取消任务。",
                                    step, title
                                ),
                                usage: total_usage,
                                success: false,
                                cancelled: true,
                                cancel_reason: Some(format!(
                                    "无人值守模式步骤 {}「{}」恢复等待超时，已自动取消任务",
                                    step, title
                                )),
                                step_summaries: Vec::new(),
                                wd_mem_notes: Vec::new(),
                            };
                        }
                    }
                } else {
                    crate::agent::run::awaiting_decision(app, awaiting, recovery.wait(cancel)).await
                };
                match decision {
                    RecoveryDecision::Retry => {
                        graph.update_node(
                            &task_node_id,
                            json!({ "status": "retrying", "retryCount": attempts }),
                        );
                        // 用户选择重试：显式置 retrying，画布闪「重试中」再翻 running。
                        events::emit_step_retrying(app, step, total, &title);
                        events::emit_step_started(app, step, total, &title);
                        events::emit_status(app, &format!("步骤 {}/{}：用户选择重试", step, total));
                    }
                    RecoveryDecision::Skip => {
                        // 步骤被跳过 = 这一轮没完全干成，运行终态记 partial 而非 succeeded（M1-3）。
                        crate::agent::events::mark_run_degraded(format!(
                            "步骤 {step}「{title}」失败后被跳过，未真正完成"
                        ));
                        graph.update_node(
                            &task_node_id,
                            json!({
                                "status": "skipped",
                                "summary": "（已跳过：用户选择跳过该步骤）".to_string(),
                            }),
                        );
                        events::emit_step_finished(app, step, total, &title, true, "（已跳过）", false, "（已跳过，未做客观校验）", true);
                    }
                    RecoveryDecision::Takeover(g) => {
                        // 「继续并托管」= 让用户把决策权交回 Agent 自愈。若用户未手写补充指示，
                        // 不能原样重跑（否则同一破碎的 success_criteria → 同一校验失败 → 又弹同一窗，
                        // 死循环且「根本不管用」）。改为自动把上次校验失败原因回灌为 guidance，
                        // 让 Agent 带着诊断自主修复后重试。
                        let guidance = if g.trim().is_empty() {
                            let reason = blocked_reason.trim();
                            if reason.is_empty() {
                                "上次执行未闭环，请自主诊断根因并修复后重试。".to_string()
                            } else {
                                format!(
                                    "上次执行未闭环，失败原因如下，请基于该诊断自主修复后重试（不要重复同样的做法）：\n{reason}"
                                )
                            }
                        } else {
                            g
                        };
                        graph.update_node(
                            &task_node_id,
                            json!({ "status": "retrying", "retryCount": attempts, "guidance": guidance }),
                        );
                        // 用户接管并补充指示后重试：显式置 retrying。
                        events::emit_step_retrying(app, step, total, &title);
                        events::emit_step_started(app, step, total, &title);
                        events::emit_status(
                            app,
                            &format!("步骤 {}/{}：用户接管并补充指示后重试", step, total),
                        );
                    }
                    RecoveryDecision::ChangeApproach(g) => {
                        // 改方案（Phase 2b 启用）：回灌错误摘要 + 已试路径，要求 Agent 换思路重规划。
                        // 2a 尚未接前端「改方案」按钮，此臂为穷尽匹配占位，行为与 Takeover 一致（带诊断重试）。
                        let guidance = if g.trim().is_empty() {
                            let reason = blocked_reason.trim();
                            if reason.is_empty() {
                                "上次执行未闭环，请换一种思路重规划后重试（不要重复同样的做法）。".to_string()
                            } else {
                                format!(
                                    "上次执行未闭环，失败原因如下，请换一种思路重规划后重试（不要重复同样的做法）：\n{reason}"
                                )
                            }
                        } else {
                            g
                        };
                        graph.update_node(
                            &task_node_id,
                            json!({ "status": "retrying", "retryCount": attempts, "guidance": guidance }),
                        );
                        // 用户要求改方案后重试：显式置 retrying。
                        events::emit_step_retrying(app, step, total, &title);
                        events::emit_step_started(app, step, total, &title);
                        events::emit_status(
                            app,
                            &format!("步骤 {}/{}：用户要求改方案后重试", step, total),
                        );
                    }
                    RecoveryDecision::Cancel => {
                        return PipelineResult {
                            final_text: "任务已被用户取消。".to_string(),
                            usage: total_usage,
                            success: false,
                            cancelled: true,
                            cancel_reason: None,
                            step_summaries: Vec::new(),
                            wd_mem_notes: Vec::new(),
                        };
                    }
                }
            }
            // 循环回到就绪判定：被恢复的步骤（status=retrying，topo_ready 已识别为可重跑态）将重新被拾起执行。
            continue;
        }
    }

    // 全部子任务闭环：自检验证（基于真实产物合成 selfcheck 层思考，供轨迹视图按层着色）。
    // 遍历图会话任务节点统计（成功闭环 / 跳过 / 产物），不臆造未发生的校验。
    {
        // 自检验证只统计本轮（非 obsolete）任务，排除上一轮被取代的历史节点。
        let tasks: Vec<_> = graph
            .session_tasks(session_id)
            .into_iter()
            .filter(|n| {
                let s = n.props.get("status").and_then(|v| v.as_str()).unwrap_or("");
                s != "obsolete"
            })
            .collect();
        let real_ok = tasks
            .iter()
            .filter(|n| {
                let s = n.props.get("status").and_then(|v| v.as_str()).unwrap_or("");
                let skipped = n.props.get("skipped").and_then(|v| v.as_bool()).unwrap_or(false);
                // B01·F-T6-04：只读勘查步不算"完成步数"——勘查不产生交付物，
                // 算进完成度会让"只读了一圈"冒充交付（类 D 机检连带口径）。
                let ro = n.props.get("readOnly").and_then(|v| v.as_bool()).unwrap_or(false);
                s == "completed" && !skipped && !ro
            })
            .count();
        let skip_count = tasks
            .iter()
            .filter(|n| n.props.get("status").and_then(|v| v.as_str()) == Some("skipped"))
            .count();
        let mut art_count: usize = 0;
        let mut art_names: Vec<String> = Vec::new();
        for n in &tasks {
            for a in graph.task_artifacts(&n.id) {
                art_count += 1;
                if let Some(d) = a.props.get("description").and_then(|v| v.as_str()) {
                    art_names.push(d.to_string());
                }
            }
        }
        let skip_note = if skip_count > 0 {
            format!("（{skip_count} 个被跳过）")
        } else {
            String::new()
        };
        let mut sc = format!(
            "自检验证：共 {} 个规划步骤，{} 个成功闭环{}，产出 {} 个文件产物。",
            total, real_ok, skip_note, art_count
        );
        if art_count > 0 {
            sc.push_str(&format!(" 产物：{}。", art_names.join("、")));
        }
        events::emit_thinking_chunk(app, &sc, true, "selfcheck");
    }

    // 全部子任务闭环：合并全局执行视图（从图会话任务节点读取，跳过步用 ⏭️ 单独标注）。
    // 最终答复：直接给出各步骤的实际产出摘要，不再前置用户问题、不再加「执行过程回顾」脚手架
    // 与 ✅/⏭️ 步骤标题（用户明确要求简洁、去 AI 味）。多步以空行分隔，单步即为该步摘要。
    // 最终答复只聚合本轮（非 obsolete）任务的摘要：排除上一轮被 `plan_to_graph` 置为
    // `obsolete` 的历史步骤，否则同会话多轮会把 phase5/phase6/phase7/phase8 等历史 summary
    // 全拼进回复（用户实测「回复文字复述所有历史步骤」的根因）。
    // 图驱动回复：仅聚合本轮（非 obsolete）TaskNode 的真实数据，杜绝「模型 summary 复述历史文件名」。
    // 产物文件名优先取自本步 TaskNode 的 success_criteria.target —— 这是 planner 从用户当轮 prompt
    // 解析的真实目标文件（写进图，不含任何历史文件名污染）；无文件任务（target 为空）才降级用模型
    // summary（纯对话/读取类，无历史文件名污染风险）。失败/跳过步用图节点 status 与 summary（图真实错误）。
    let tasks: Vec<_> = graph
        .session_tasks(session_id)
        .into_iter()
        .filter(|n| {
            let s = n.props.get("status").and_then(|v| v.as_str()).unwrap_or("");
            s != "obsolete"
        })
        .collect();
    // 各成功步骤的模型 summary（M0 forced_memory_settle 输入增强）：与 review_lines 同步收集，
    // 供记忆提炼使用——final_text 面向用户不包含产物型步骤的 summary（去 AI 味），提炼器需要。
    let mut step_summaries: Vec<String> = Vec::new();
    // 聚合中间结构（2026-09-18：先收集再组装，支持「相同兜底文案多步合并」，避免
    // final_text 尾部出现 N 行一字不差的重复——用户实测三连重复观感极差）。
    struct AggLine {
        title: String,
        content: String,
    }
    let mut lines: Vec<AggLine> = Vec::new();
    for n in &tasks {
        let step = n.props.get("step").and_then(|v| v.as_u64()).unwrap_or(0);
        let status = n.props.get("status").and_then(|v| v.as_str()).unwrap_or("");
        let verified = n.props.get("verified").and_then(|v| v.as_bool()).unwrap_or(false);
        let title = n
            .props
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let summary = n
            .props
            .get("summary")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        // 从图读取本步真实目标文件（planner 写入的 success_criteria.target），代码层约束，非 prompt。
        let mut names: Vec<String> = Vec::new();
        if let Some(plan) = graph.task_to_plan(&n.id) {
            for t in plan.success_criteria.iter().filter_map(|c| c.target.clone()) {
                let t = t.trim();
                if t.is_empty() {
                    continue;
                }
                let name = std::path::Path::new(t)
                    .file_name()
                    .and_then(|f| f.to_str())
                    .unwrap_or(t)
                    .to_string();
                if !names.contains(&name) {
                    names.push(name);
                }
            }
        }
        // 日志保留「步骤 N」便于定位（用户回复中不展示，去 AI 味、简洁）。
        tracing::info!(
            "[agent] pipeline: 回复聚合 步骤 {} status={} 产物={:?} summary_len={}",
            step,
            status,
            names,
            summary.len()
        );
            // 回复面向用户，不展示「步骤 N」这类内部调度术语（用户明确要求去 AI 味、简洁）。
            // 2026-09-18 用户反馈「正文就几行」：聚合行此前只有「已生成/更新 X」模板行——
            // 与执行图的百级节点完全不成比例。现补上每步实质内容（summary clip 500），
            // 让终态回复可读：产物清单 + 该步做了什么/结论是什么。
            let content = match status {
                "completed" => {
                    if !summary.is_empty() {
                        // M0：无论产物型与否，成功步的 summary 一并收集供记忆提炼（提炼器需要
                        // 看到任务真实产出内容；final_text 对产物型步骤只保留模板行）。
                        step_summaries.push(summary.clone());
                    }
                    // B01·F-T6-04：只读勘查步的 head 显式标注，不落「暂定完成」——
                    // 它本来就不以客观校验收口（recon 提交无判据），不是"缺依据"。
                    let read_only_agg = n
                        .props
                        .get("readOnly")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let head = if read_only_agg {
                        "（只读勘查，不产出交付物）".to_string()
                    } else if !names.is_empty() {
                        format!("已生成/更新 {}", names.join("、"))
                    } else if verified {
                        String::new()
                    } else {
                        "（暂定完成：无客观依据，建议人工确认）".to_string()
                    };
                    // 实质内容段：模型终态汇报作为用户可见正文。2026-09-21 修订（轮 9 实锤）：
                    // clip(500) 是日志截断（带「…(共N字符)」注记），把单步问答任务的完整
                    // 回答砍成 530 字摘要并落库——问答/检索型任务的正文就是回答本身，
                    // 放宽到 4000 且改用无注记截断（clip_plain）；多步任务的各步摘要
                    // 通常远短于该值，聚合体积风险可控。
                    let body = if summary.is_empty() {
                        String::new()
                    } else {
                        format!("\n{}", runtime::clip_plain(&summary, 4000))
                    };
                    if head.is_empty() {
                        body.trim_start().to_string()
                    } else {
                        format!("{head}{body}")
                    }
                }
            "failed" => {
                if !summary.is_empty() {
                    format!("执行失败 - {}", summary)
                } else {
                    "执行失败".to_string()
                }
            }
            "skipped" => {
                if title.is_empty() {
                    "已跳过".to_string()
                } else {
                    // 跳过行带步骤标题：用户从终态回复即可知道哪一步没完成、没完成的是什么
                    format!("已跳过：{title}（预算耗尽或重试无效，未产出交付，建议单独重跑该步）")
                }
            }
            _ => {
                if !summary.is_empty() {
                    summary
                } else {
                    continue;
                }
            }
        };
        lines.push(AggLine { title, content });
    }
    // 相同 content 合并（兜底成功闭环的多步文案一字不差时）：一行汇总 + 列出步骤名。
    // 例：三行「本步骤已通过客观校验完成…」→「本步骤已通过客观校验完成…（落实测试规范、落实 CLI 设计约定、落实日志输出约定）」
    let mut review_lines: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < lines.len() {
        let content = lines[i].content.clone();
        let mut same = Vec::new();
        let mut j = i;
        while j < lines.len() && lines[j].content == content {
            if !lines[j].title.is_empty() {
                same.push(lines[j].title.clone());
            }
            j += 1;
        }
        if same.len() > 1 {
            review_lines.push(format!("{content}（{}）", same.join("、")));
        } else {
            review_lines.push(content);
        }
        i = j;
    }
    let final_text = if review_lines.is_empty() {
        "任务已完成。".to_string()
    } else {
        review_lines.join("\n\n")
    };
    tracing::info!(
        "[agent] pipeline: 全部 {} 个子任务闭环，总 usage=({},{})",
        total, total_usage.0, total_usage.1,
    );
    // B01·F-T6-04/05（类 D/E 机检 `zero_change_write_step_never_closes_done`）：
    // 写类步骤存在而本次没有任何业务文件改动 ⇒ 零交付。经 mark_run_zero_change 落
    // `decide_terminal`，ended_reason 给专门码 no_effective_change（FAILED），不再落
    // completed_with_skips 假绿。判定细节见 detect_zero_change / is_engine_internal_path。
    if let Some(detail) = detect_zero_change(graph, session_id, &all_changed_files) {
        tracing::warn!("[agent] pipeline: 零交付运行，落 no_effective_change：{}", detail);
        events::mark_run_zero_change(detail);
    }
    PipelineResult {
        final_text,
        usage: total_usage,
        success: true,
        step_summaries,
        wd_mem_notes,
        cancelled: false,
        cancel_reason: None,
    }
}

/// 引擎内部路径判定（B01 零交付判据用）：`.wd_mem/` 记忆区是引擎自己的状态目录，
/// 写进去不算业务交付（C2-1 现场：唯一产物是 `.wd_mem/recon.md` 却被记成有产出）。
/// F-T6-02 的"唯一事实源"机检（快照/台账/撤销三处统一查它）属后续批次；
/// 本函数是 pipeline 层的局部判定，路径统一归一 `/` 后匹配。
fn is_engine_internal_path(p: &str) -> bool {
    p.replace('\\', "/").contains(".wd_mem/")
}

/// 零交付判定（B01·F-T6-04/05，纯函数便于机检）：本轮（非 obsolete）任务里存在
/// 写类步骤（非 read_only），且全部改动文件都是引擎内部文件或没有改动 ⇒ Some(结论文本)。
/// 判定与标记分离：本函数只回答"是不是零交付"，`mark_run_zero_change` 由 run_pipeline 调用。
///  - 只有只读步的运行（纯勘查计划）⇒ None（勘查本来就不该产出业务文件）；
///  - 有任何业务文件改动 ⇒ None（有真实交付，走原有终态判据）。
fn detect_zero_change(
    graph: &KnowledgeGraph,
    session_id: &str,
    changed_files: &[String],
) -> Option<String> {
    let write_steps = graph
        .session_tasks(session_id)
        .iter()
        .filter(|n| {
            let s = n.props.get("status").and_then(|v| v.as_str()).unwrap_or("");
            s != "obsolete"
        })
        .filter(|n| {
            graph
                .task_to_plan(&n.id)
                .map(|p| !p.read_only)
                .unwrap_or(false)
        })
        .count();
    if write_steps == 0 {
        return None;
    }
    let business = changed_files.iter().filter(|p| !is_engine_internal_path(p)).count();
    if business > 0 {
        return None;
    }
    Some(format!(
        "本次运行含 {write_steps} 个写类步骤，但没有改动任何业务文件（引擎内部记忆区文件不算交付）——本次交付为零"
    ))
}

/// 超轮熔断的面向用户收尾文案（B01·F-T6-06，抽成纯函数以便机检）。
///
/// 零改动时禁止出现「产物初核通过」——没有产物说"初核通过"是假绿（F-T6-04 现场：
/// 同一句文案出现在三条零改动运行的 reply 里，而 diff.changed.length=0）。
/// 空 success_criteria 与「有 criteria 但全是存在性检查（target 指向已存在的待改文件，
/// file_exists 不改也过）」分档披露；有改动时维持原两档文案。
fn circuit_breaker_summary(
    task: &PlanSubTask,
    changed_files: &[String],
    verified_flag: bool,
) -> String {
    if changed_files.is_empty() {
        let basis = if task.success_criteria.is_empty() {
            "未声明成功判据"
        } else {
            "声明的判据未对应任何文件改动"
        };
        return format!(
            "「{}」执行轮次达预算上限，本步没有产出任何文件改动（{basis}；暂定完成，建议人工复核）",
            task.title
        );
    }
    let names: Vec<String> = changed_files
        .iter()
        .map(|p| {
            std::path::Path::new(p)
                .file_name()
                .and_then(|f| f.to_str())
                .unwrap_or(p)
                .to_string()
        })
        .collect();
    if verified_flag {
        format!(
            "「{}」已生成/更新 {}（执行轮次达预算上限，产物经客观校验无误）",
            task.title,
            names.join("、")
        )
    } else {
        format!(
            "「{}」已生成/更新 {}（执行轮次达预算上限，产物初核通过但未经行为级验收，暂定完成，建议人工复核）",
            task.title,
            names.join("、")
        )
    }
}

/// 从任务节点读取 (step, title)，供事件推送。
fn node_step_title(graph: &KnowledgeGraph, id: &str) -> (usize, String) {
    match graph.get_node(id) {
        Some(n) => (
            n.props.get("step").and_then(|v| v.as_u64()).unwrap_or(0) as usize,
            n.props
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
        ),
        None => (0, String::new()),
    }
}

/// T1③：同因失败签名——**看动作，不看散文**。优先级：
/// 1. `failed_command`：失败工具的真实入参（命令文本 / 脚本路径 / 序列化 args，见 `tool_round::tool_command`）；
/// 2. 只有本轮没有任何工具失败时，才退回失败摘要，并加 `ans:` 前缀与命令类签名隔离。
///
/// 归一化只折叠空白：命令里的大小写与参数本来就是不同动作，归一过头（比如转小写）
/// 会把 `pytest` 与 `PYTEST_IGNORE=1 pytest` 判成同因，那是另一种误杀。
fn fail_sig(out: &SubTaskOutput) -> String {
    let norm = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    match out.failed_command.as_deref().map(str::trim) {
        Some(cmd) if !cmd.is_empty() => {
            format!("cmd:{}", norm(cmd).chars().take(160).collect::<String>())
        }
        _ => format!(
            "ans:{}",
            norm(&out.summary).chars().take(120).collect::<String>()
        ),
    }
}

/// 把这一步的逐条消息装进出栈结果（T5-c · 修 P6 的前半边）。
///
/// 为什么是一个函数而不是"每条出口自己写一遍 `transcript`"：`run_subtask` 有 **13 条出口**
/// （取消 / LLM 失败 / 校验未过 / 预算熔断 / 正常闭环…），漏任何一条的后果不是报错，
/// 而是那一步的 transcript 静默为空——恰好复现 P6 那个"看起来有、实际是空地"的形态。
/// 出口统一包一层，编译器与下面的源码扫描（`every_subtask_exit_carries_its_transcript`）
/// 一起钉住条数，新增出口不包就红。
///
/// 裁剪在这做而不在调用方做：越靠后的轮次越接近现场，`keep_recent_full` 保住尾部，
/// 早先的工具报文压成占位——逐条消息的**结构与顺序**完整保留，体积有上限。
fn with_transcript(mut out: SubTaskOutput, messages: &[Value]) -> SubTaskOutput {
    out.transcript = clip_transcript(messages);
    out
}

/// 逐步报文的体积上限（字符）。判据是"下一步/下一个人要能照着这段话接下去"，
/// 不是"逐字节复刻模型收到过什么"——后者已经在 T4-a 的量测里证明会顶穿跨轮前缀。
const TRANSCRIPT_MAX_CHARS: usize = 120_000;
/// 尾部保留完整报文的条数（越靠后越要紧：最后的工具结果决定这一步的结论）。
const TRANSCRIPT_KEEP_FULL: usize = 6;

/// 裁剪逐步报文：保留 role / content 摘要 / tool_calls 名称与参数键，
/// 超预算时把靠前的 tool 正文压成占位符。顺序与条数**不变**，所以回放时协议仍然自洽。
fn clip_transcript(messages: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::with_capacity(messages.len());
    let total: usize = messages.iter().map(|m| m.to_string().chars().count()).sum();
    let need_trim = total > TRANSCRIPT_MAX_CHARS;
    let keep_from = messages.len().saturating_sub(TRANSCRIPT_KEEP_FULL);
    for (i, m) in messages.iter().enumerate() {
        if !need_trim || i >= keep_from {
            out.push(m.clone());
            continue;
        }
        let mut clipped = m.clone();
        if let Some(content) = m.get("content").and_then(|v| v.as_str()) {
            if content.chars().count() > 400 {
                if let Some(obj) = clipped.as_object_mut() {
                    obj.insert(
                        "content".to_string(),
                        Value::String(format!("{}…[早期报文已裁剪]", runtime::clip(content, 200))),
                    );
                }
            }
        }
        out.push(clipped);
    }
    out
}

/// 免预算轮上限（B01·F-T6-03/11）：整轮只有「本步已读过的 read_file」时不计入工具轮
/// 预算，但设上限防无限重读循环——超限后恢复计数，熔断照常兜底。
const MAX_FREE_READ_ROUNDS: usize = 3;

/// 工具轮预算推进（B01，纯函数便于机检 `repeated_full_read_within_step_is_free` 的
/// 预算侧断言）：缓存命中轮（本轮全部工具调用都是本步已读过的 read_file）不消耗
/// 工具轮预算；超上限后恢复消耗。返回 (新工具轮数, 新免预算轮数)。
fn advance_tool_budget(
    tool_iterations: usize,
    free_rounds: usize,
    round_is_free: bool,
) -> (usize, usize) {
    if round_is_free && free_rounds < MAX_FREE_READ_ROUNDS {
        (tool_iterations, free_rounds + 1)
    } else {
        (tool_iterations + 1, free_rounds)
    }
}

/// 预测本轮是否「纯缓存命中读」（B01）：全部工具调用都是 native__read_file，且其 path
/// 经 PathGuard 解析后已在 `step_reads`（本步已全文读过 ⇒ 执行时必返回短标记）。
/// 预测与实际有极窄偏差窗（读后文件在同轮内被外部删除），方向保守（少免一轮预算），
/// 不影响熔断正确性。预算推进用预测值而非执行后 stats：熔断判定保持在工具执行**前**
/// （超限轮的工具调用不执行——原语义，不因 B01 改动）。
fn round_is_free_read_round(
    outcome: &runtime::StreamOutcome,
    ctx: &ToolContext,
) -> bool {
    if outcome.tool_calls.is_empty() {
        return false;
    }
    outcome.tool_calls.iter().all(|tc| {
        let name = tc
            .get("function")
            .and_then(|f| f.get("name"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if name != "native__read_file" {
            return false;
        }
        let args = tc
            .get("function")
            .and_then(|f| f.get("arguments"))
            .and_then(|v| match v {
                Value::String(s) => serde_json::from_str::<Value>(s).ok(),
                other => Some(other.clone()),
            });
        let path = args
            .as_ref()
            .and_then(|a| a.get("path"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if path.trim().is_empty() {
            return false;
        }
        match crate::agent::engine::tools::PathGuard::check(path.trim(), ctx) {
            Ok(abs) => ctx
                .step_reads
                .lock()
                .map(|s| s.contains(&abs))
                .unwrap_or(false),
            Err(_) => false,
        }
    })
}

/// 执行单个原子子任务（微 ReAct 循环，独立上下文）。
/// 返回 (子任务结算输出, 本次真实 token 用量)。
#[allow(clippy::too_many_arguments)]
async fn run_subtask(
    app: &AppHandle,
    cfg: &AgentRuntimeConfig,
    registry: &ToolRegistry,
    ctx: &ToolContext,
    approval: &ApprovalManager,
    task: PlanSubTask,
    total: usize,
    prior_summary: String,
    cancel: &Arc<AtomicBool>,
    guidance: String,
    // P2-1 滚动会话背景（来自 load_session_background）：非空时作为「会话背景摘要」段注入 user 消息，
    // 让工具型子任务感知「用户说过什么 / 已确认什么结论」，但不感知工具报文。空则不注入（保持现状）。
    background: &str,
    // 跨步骤累积运行类工具结构化结果（会话级，见 run_pipeline）。校验 `command_succeeded` / `stdout_contains` 时，
    // 与当前步骤自身结果合并传入校验器，使更早步骤已跑出的测试通过证据（退出码/输出）可被后续步骤复用。
    session_tool_outputs: &Arc<Mutex<Vec<RunOutcome>>>,

    // S2（§4.11）InjectMailbox 安全点钩子（见 run_pipeline 注释）。
    inject_hook: Option<&InjectHook>,
    // T5-b：本步开工时要带上的持续引导（见 `CarriedGuidance`）。
    carried_guidance: Option<&CarriedGuidance>,
) -> (SubTaskOutput, (u64, u64)) {
    // 认知上下文绝对隔离：崭新的 messages，0 历史包袱。
    let t0 = Instant::now(); // 子任务级耗时基准（闭环日志用）
    // M1-A 终态提交槽：`native__submit_step_result` 写、本函数读。
    // 必须**换掉**共享 ctx 里的那个 Arc 而不是复用：外层 `ctx` 是同批步骤共用的
    // （`run_subtask` 由 join_all 并发调度），共用一个槽 = A 步的提交被判给 B 步。
    // 其余字段（含 run_outcomes 的 Arc）保持共享，工具轮行为与改动前一致。
    let submit_slot: Arc<Mutex<Option<StepSubmission>>> = Arc::new(Mutex::new(None));
    let mut step_ctx = ctx.clone();
    step_ctx.step_submit = submit_slot.clone();
    // B01·F-T6-04/11：只读勘查步标记进 ctx（submit_step_result 据此拒绝 done 收口）；
    // 本步读集换新集合（与 step_submit 同构）——「同一子任务内第二次全文读」按本集合判定。
    step_ctx.step_read_only = task.read_only;
    step_ctx.step_reads = Arc::new(Mutex::new(std::collections::HashSet::new()));
    let ctx = &step_ctx;
    // 工具轮分级（Batch C，2026-09-23）：guidance 非空 = 带诊断回灌的修复型轮次，
    // 预算放宽（基线 + 修复加成），详见 subtask_iteration_budget。
    let repair_round = !guidance.trim().is_empty();
    let iter_budget = subtask_iteration_budget(repair_round);
    if repair_round {
        tracing::info!(
            "[agent] pipeline: 子任务 step={} 为修复型轮次（带诊断回灌），工具轮预算 {}（基线 {}）",
            task.step, iter_budget, MAX_SUBTASK_ITERATIONS
        );
    }
    let prior = if prior_summary.trim().is_empty() {
        "（无，你是第一个步骤）".to_string()
    } else {
        prior_summary
    };
    // 把本步骤声明的 success_criteria 转成「硬性产出要求」注入执行 prompt，
    // 让执行器写出的文件名/路径与校验器检查的前置条件严格一致。
    // 修复 LLM「计划端命名」与「执行端命名」自相矛盾导致客观校验误判未闭环的问题
    // （例如 planner 声明产出 bnb_weekly_summary_forecast.md，执行端却写成 bnb_weekly_report.md）。
    let criteria_hint = if task.success_criteria.is_empty() {
        String::new()
    } else {
        let mut lines: Vec<String> = vec![
            "【本步骤成功判定的硬性产出要求（必须严格满足；文件名/路径须与之一致，不要自行改名或合并到其他文件）】："
                .to_string(),
        ];
        for c in &task.success_criteria {
            let ct = c.check_type.to_lowercase();
            match ct.as_str() {
                "tool_uses_min" => {
                    let need = c.threshold.unwrap_or(1);
                    lines.push(format!(
                        "- 至少发起 {} 次工具调用（先检索/执行，再总结；不得零操作直接作答）",
                        need
                    ));
                }
                "file_nonempty" | "file_exists" | "directory_exists" | "excel_row_count" => {
                    if let Some(t) = &c.target {
                        lines.push(format!(
                            "  - 必须生成并保留{}{}",
                            if ct == "directory_exists" { "目录：" } else { "文件：" },
                            t
                        ));
                    }
                }
                "json_valid" => {
                    if let Some(t) = &c.target {
                        lines.push(format!("  - 文件 {t} 必须是合法 JSON"));
                    }
                }
                "text_contains" => {
                    if let Some(t) = &c.target {
                        let v = c.value.clone().unwrap_or_default();
                        // 多关键词（| 分隔）渲染为「任一即可」清单，与 verifier 的多候选容错一致。
                        let cands: Vec<&str> = v
                            .split('|')
                            .map(|x| x.trim())
                            .filter(|x| !x.is_empty())
                            .collect();
                        let req = if cands.len() > 1 {
                            format!(
                                "  - 文件 {t} 内容须包含以下任一关键词即可：{}",
                                cands.join(" / ")
                            )
                        } else {
                            format!("  - 文件 {t} 内容须包含：{v}")
                        };
                        lines.push(req);
                    }
                }
                "stdout_contains" | "tool_output_contains" => {
                    // 流类判定：强调「工具运行输出（stdout）」而非文件，避免执行端误去读不存在的 stdout 文件。
                    let v = c.value.clone().unwrap_or_default();
                    let cands: Vec<&str> = v
                        .split('|')
                        .map(|x| x.trim())
                        .filter(|x| !x.is_empty())
                        .collect();
                    let req = if cands.len() > 1 {
                        format!(
                            "  - 工具运行输出（stdout）须包含以下任一关键词即可：{}",
                            cands.join(" / ")
                        )
                    } else {
                        format!("  - 工具运行输出（stdout）须包含：{v}")
                    };
                    lines.push(req);
                }
                "text_min_lines" => {
                    if let Some(t) = &c.target {
                        let n = c.threshold.unwrap_or(1);
                        lines.push(format!("  - 文件 {t} 行数须 ≥ {n}"));
                    }
                }
                other => {
                    if let Some(t) = &c.target {
                        lines.push(format!("  - 校验 {other}：{t}"));
                    }
                }
            }
        }
        if lines.len() > 1 {
            format!("\n\n{}\n", lines.join("\n"))
        } else {
            String::new()
        }
    };
    // 本步骤核心任务内容（独立于会话背景，便于 background 段按需前置拼接）。
    // 注：文件名/回复准确性约束已改为图驱动（见上方 run_pipeline 最终回复从 success_criteria.target
    // 聚合真实产物；context.rs §5.9 背景只注入历史步骤 title 而非文件名），此处不再用 prompt 软约束
    // （小模型易忽略且不可靠）。
    let task_content = format!(
        "【当前任务目标（步骤 {}/{}）】：{}\n任务详述：{}\n\n【前序步骤已交付产物】：\n{}{}\n\n请直接使用对应工具执行当前步骤。本步骤必须以调用 `native__submit_step_result` 结束（{}这是流水线认定本步结束的唯一途径，只发文字汇报不算结束。{}",
        task.step, total, task.title, task.description, prior, criteria_hint,
        if task.read_only {
            // B01·F-T6-04：只读勘查步的收口协议——不得用 done（勘查不产出交付物）。
            "本步骤是只读勘查步：只调研、不改业务文件，收口必须用 state=\"recon\"（done 会被拒绝）；summary 写勘查结论，evidence 写关键发现（文件:行号 或 结论要点）。"
        } else {
            "state=done/blocked/failed，done 须带 evidence：产出文件完整路径 / 命令退出码 / 测试结果——"
        },
        if guidance.trim().is_empty() {
            String::new()
        } else {
            format!(
                "\n\n【用户手动补充指示（接管/重试时提供）】：{}\n请结合该指示重新执行本步骤。",
                guidance.trim()
            )
        }
    );
    // 技能指引段：把已绑定技能的工作流注入 user 消息（替代「模型先调 skill__xxx 拿指引再干活」的浪费轮次）。
    // 空（未绑定技能）则不插入。
    let skill_guidance = build_skill_guidance(&cfg.skill_tools);
    // P2-1 会话背景摘要段：仅进当前轮 user 消息（不污染 system_prompt，避免影响其他会话），
    // 为空（无滚动摘要 / squad session_id=None）则不插入，子任务 prompt 与现状完全一致。
    let user_content = if background.trim().is_empty() {
        if skill_guidance.is_empty() {
            task_content
        } else {
            format!("{}\n\n{}", skill_guidance, task_content)
        }
    } else {
        let bg = format!("【会话背景摘要】\n{}\n\n{}", background.trim(), task_content);
        if skill_guidance.is_empty() {
            bg
        } else {
            format!("{}\n\n{}", skill_guidance, bg)
        }
    };
    // C 块：图驱动「仅可见」摘要注入 system prompt（体积受控，非约束指令）。
    // 从磁盘只读重开图，避开与 run_pipeline 的 &mut graph 借用冲突，并反映已落盘的最新边。
    let graph_digest = ctx
        .workspace
        .as_ref()
        .and_then(|p| p.to_str())
        .map(|ws| {
            KnowledgeGraph::open(Some(ws))
                .ok()
                .map(|g| g.system_prompt_digest(cfg.session_id.as_deref()))
                .unwrap_or_default()
        })
        .unwrap_or_default();
    // 全局交互准则前置（任务完成后不弹「推荐」选择窗，符合用户设定）。
    //
    // T4-a：`system_prompt` 从此**只由起播时就定死的两段**组成——`GLOBAL_AGENT_RULES` 是编译期
    // 常量，`cfg.system_prompt` 在 `load_config` 里只算一次并固化（config_loader.rs:726 注释）。
    // 于是"一次运行内 messages[0] 逐字节不变"这条判据才立得住。
    // 原先这里还拼了 `graph_digest`：它内含实时的节点数/边数/会话数与各步骤状态
    // （`graph.rs:432-445`），**每个子任务都不同**，等于把整段最贵的前缀的缓存命中亲手打断
    // ——实测累计 prompt 里 99.2% 是重复发送的基线，这一处就是基线里唯一会动的那段。
    // 现在把它挪到 user 消息尾部（user 消息本来就每步都变，放那里不损失任何东西）。
    let system_prompt = format!("{}\n\n{}", GLOBAL_AGENT_RULES, cfg.system_prompt);
    let user_content = if graph_digest.is_empty() {
        user_content
    } else {
        format!("{}\n\n{}", user_content, graph_digest)
    };
    // T5-b：把"用户运行中补的话"带进这一步（每一步是独立上下文，不带就随上一步一起结束）。
    // 拼在 user 消息而不是 system：system 是跨步骤逐字节不变的那段前缀（T4-a 的缓存判据），
    // user 消息本来就每步都变，放这里一分钱缓存都不破。
    let user_content = match carried_guidance.and_then(|f| f()) {
        Some(block) if !block.trim().is_empty() => format!("{user_content}\n\n{block}"),
        _ => user_content,
    };
    let mut messages: Vec<Value> = vec![
        json!({ "role": "system", "content": &system_prompt }),
        json!({
            "role": "user",
            "content": user_content
        }),
    ];
    // 台账 F4（2026-09-27）：复合任务的当轮附件在此注入——build_context_messages 只覆盖
    // simple_chat 路径，pipeline 子任务此前整体丢附件（C1-2/C1-6/E9-4 三例同源：附件数=1
    // 却永不落盘 .attachments）。每个子任务都注入（仅路径提示块，体积小）。
    crate::agent::engine::context::inject_attachments(&mut messages, &cfg.attachments, &cfg.workspace);

    let tools = registry.get_tools_for_llm();
    let mut usage: (u64, u64) = (0, 0);
    let mut consecutive_errors = 0usize;

    tracing::info!(
        "[agent] pipeline: 子任务开始 step={}/{} title={} 工具数={}",
        task.step,
        total,
        task.title,
        tools.len(),
    );

    let mut round = 0usize; // 总 LLM 轮次（仅日志用）
    let mut tool_iterations = 0usize; // 工具轮次（计入预算；终态汇报轮不计入）
    // B01·F-T6-03/11：免预算轮已用次数（上限 MAX_FREE_READ_ROUNDS）。
    let mut free_read_rounds = 0usize;
    let mut last_tool_error: Option<String> = None; // 最近一次工具失败的错误（回显到恢复面板原因）
    let mut last_failed_command: Option<String> = None; // 最近一次失败工具的命令文本（供恢复面板回显）
    let mut risk_target = false; // 本轮是否有工具动过受保护位置/越出工作区（恢复分档 A/B 的事实来源）
    let mut changed_files: Vec<String> = Vec::new(); // 本子任务实际改动过的文件（2b-2 接管面板展示）
    let mut read_files: Vec<String> = Vec::new(); // 本子任务实际读取过的文件（阶段二图驱动 Read 边）
    let mut tool_outputs: Vec<RunOutcome> = Vec::new(); // 本子任务运行类工具结果聚合（含退出码，供 verifier 通用判定）
    let mut submit_nudges = 0usize; // 已催提交次数（M1-A，上限 MAX_SUBMIT_NUDGES）

    loop {
        // 每轮开始前检查取消：用户点击「停止」后，下一轮边界立即终止本子任务，
        // 不再发起新的 LLM 调用（正在进行的流会在 call_llm_stream 内部断流）。
        if cancel.load(std::sync::atomic::Ordering::SeqCst) {
            tracing::info!(
                "[agent] pipeline: 子任务 step={} 第 {} 轮前检测到取消信号，终止",
                task.step, round,
            );
            return (
                with_transcript(SubTaskOutput {
                    cancelled: true,
                    failed_command: last_failed_command.clone(),
                    ..SubTaskOutput::base(&task, "任务已被用户取消".to_string(), false, &changed_files, &read_files)
                }, messages.as_slice()),
                usage,
            );
        }
        // S2（§4.11）：InjectMailbox 安全点消费——工具轮边界（上一轮工具结果已齐、下一轮 LLM
        // 调用前）注入用户插话为 user 消息；绝不撕裂工具调用（无「强杀当前工具」），注入后
        // 随后的 sanitize_message_sequence 自然保证协议安全（§4.11.3 安全点表主路径）。
        if let Some(hook) = inject_hook {
            for text in hook() {
                if !text.is_empty() {
                    messages.push(json!({ "role": "user", "content": text }));
                }
            }
        }
        round += 1;
        // 协议安全过滤：每次调用前无条件执行配对自检（彻底防 400）。
        runtime::sanitize_message_sequence(&mut messages);

        // LLM 调用（含瞬态错误自动重试 + 指数退避）：429/网络抖动/超时等瞬态故障
        // 不再直接抛给用户恢复面板，避免把可自愈的临时故障变成人工阻塞（问题二根因）。
        let mut outcome: runtime::StreamOutcome;
        let max_llm_retry = 3u32;
        let mut llm_attempt = 0u32;
        let mut llm_err: String;
        loop {
            // reasoning 思考流式（#20260918011）：exec 层逐批推送（节流在 call_llm_stream 内）；
            // 轮末由 emit_thinking_chunk(done=true) 收尾（见下方 reasoning 终态处理）。
            let on_reasoning = |delta: &str| {
                if !delta.is_empty() {
                    events::emit_thinking_chunk(app, delta, false, "exec");
                }
            };
            match runtime::call_llm_stream(
                app,
                cfg,
                &messages,
                &tools,
                cancel,
                None,
                Some(&on_reasoning),
            )
            .await
            {
                Ok(o) => {
                    outcome = o;
                    break;
                }
                Err(e) => {
                    llm_err = e.to_string();
                    // 取消优先：已取消不再重试，直接终止。
                    if cancel.load(std::sync::atomic::Ordering::SeqCst) {
                        return (
                            with_transcript(SubTaskOutput {
                                cancelled: true,
                                failed_command: last_failed_command.clone(),
                                ..SubTaskOutput::base(&task, "任务已被用户取消".to_string(), false, &changed_files, &read_files)
                            }, messages.as_slice()),
                            usage,
                        );
                    }
                    // 烧钱护栏：4xx 客户端错误（鉴权/参数/上下文超限等）重试必然同因复败，
                    // 每次重试都是一次全量 input 白烧——立即失败上抛，仅 408/429/5xx/网络错误
                    // 属瞬态可退避重试。
                    if let Some(code) = llm_err
                        .strip_prefix("HTTP ")
                        .and_then(|s| s.split(&['：', ':'][..]).next())
                        .and_then(|s| s.trim().parse::<u16>().ok())
                    {
                        let transient = code == 408 || code == 429 || code >= 500;
                        if !transient {
                            tracing::warn!(
                                "[agent] pipeline: 子任务 step={} 第 {} 轮 LLM 返回不可恢复错误 HTTP {}，不重试直接失败：{}",
                                task.step, round, code, runtime::clip(&llm_err, 200)
                            );
                            return (
                                with_transcript(SubTaskOutput {
                                    failed_command: last_failed_command.clone(),
                                    ..SubTaskOutput::base(&task, format!("LLM 调用失败（HTTP {code}，不可恢复）：{llm_err}"), false, &changed_files, &read_files)
                                }, messages.as_slice()),
                                usage,
                            );
                        }
                    }
                    llm_attempt += 1;
                    if llm_attempt > max_llm_retry {
                        tracing::info!(
                            "[agent] pipeline: 子任务 step={} 第 {} 轮 LLM 调用重试 {} 次仍失败：{}",
                            task.step, round, max_llm_retry, llm_err
                        );
                        return (
                            with_transcript(SubTaskOutput {
                                failed_command: last_failed_command.clone(),
                                ..SubTaskOutput::base(&task, format!("LLM 调用失败：{llm_err}"), false, &changed_files, &read_files)
                            }, messages.as_slice()),
                            usage,
                        );
                    }
                    let backoff = 1000u64 * llm_attempt as u64; // 1s, 2s, 3s
                    tracing::info!(
                        "[agent] pipeline: 子任务 step={} 第 {} 轮 LLM 调用失败（瞬态），第 {}/{} 次重试，退避 {}ms：{}",
                        task.step, round, llm_attempt, max_llm_retry, backoff, llm_err
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(backoff)).await;
                }
            }
        }

        // 取消优先：流式返回后若已取消，立即终止子任务并标记取消，绝不进入下方
        // 「流式空响应回退」非流式调用——否则会把整段 prompt 再发给网关一遍（重复计费），
        // 且回退得到的决策本就作废。这是「停止按钮即时生效、不重复计费」的关键。
        if cancel.load(std::sync::atomic::Ordering::SeqCst) {
            tracing::info!(
                "[agent] pipeline: 子任务 step={} 流式返回后检测到取消信号，终止",
                task.step,
            );
            return (
                with_transcript(SubTaskOutput {
                    cancelled: true,
                    failed_command: last_failed_command.clone(),
                    ..SubTaskOutput::base(&task, "任务已被用户取消".to_string(), false, &changed_files, &read_files)
                }, messages.as_slice()),
                usage,
            );
        }
        // 流式空响应兜底：个别网关不支持流式 tool_calls，回退一次非流式拿真实决策。
        // 仅在未取消时执行（取消已在上方面退出），避免重复计费。
        if outcome.content.trim().is_empty() && outcome.tool_calls.is_empty() {
            tracing::info!(
                "[agent] pipeline: 子任务 step={} 第 {} 轮流式空响应，回退非流式兜底",
                task.step, round
            );
            match runtime::call_llm(cfg, &messages, &tools, Some(cancel)).await {
                Ok((choice, u)) => {
                    outcome = runtime::StreamOutcome {
                        content: choice
                            .get("content")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        reasoning: String::new(),
                        tool_calls: choice
                            .get("tool_calls")
                            .and_then(|v| v.as_array())
                            .cloned()
                            .unwrap_or_default(),
                        usage: u,
                        // 非流式兜底通道不携带缓存命中数。这里填 None **不是**"网关没报"，
                        // 而是"这条路径压根不推 `agent-llm-usage`"——该事件只在
                        // `call_llm_stream` 成功分支里发（llm.rs:475），所以这个字段
                        // 永远不会进事件流，也就不会把"没取"伪装成"没命中"。
                        // 缓存命中数已经落在非流式的日志行里（call_llm 的 info）。
                        cached_tokens: None,
                    };
                }
                Err(e) => {
                    return (
                        with_transcript(SubTaskOutput {
                            failed_command: last_failed_command.clone(),
                            ..SubTaskOutput::base(&task, format!("LLM 兜底调用失败：{e}"), false, &changed_files, &read_files)
                        }, messages.as_slice()),
                        usage,
                    );
                }
            }
        }
        usage.0 += outcome.usage.0;
        usage.1 += outcome.usage.1;

        tracing::info!(
            "[agent] pipeline: 子任务 step={} 第 {} 轮 LLM 返回 | 正文={}字符 tool_calls={}个 usage=({},{})",
            task.step,
            round,
            outcome.content.chars().count(),
            outcome.tool_calls.len(),
            outcome.usage.0,
            outcome.usage.1,
        );

        // 终态：无工具调用 → 产物摘要结算。
        // 关键修复：汇报轮（tool_calls 为空）不计入工具预算，确保「产物已生成、
        // 但模型把全部预算花在工具调用上、没机会发终态汇报」的子任务不会被误判未闭环。
        if outcome.tool_calls.is_empty() {
            // M1-A「正文不算终态」：模型发了一轮没有工具调用的正文（自报完成），本步仍没
            // 调用 `native__submit_step_result` → 先催一次。催过还不提交才落到下面的推断收口，
            // 且 `submitted=false`，由 run_pipeline 往台账记降级原因（整轮落 partial）。
            if submit_nudges < MAX_SUBMIT_NUDGES && !outcome.content.trim().is_empty() {
                submit_nudges += 1;
                tracing::info!(
                    "[agent] pipeline: 子任务 step={} 只发正文未提交终态，催一次（第 {} 次）",
                    task.step, submit_nudges
                );
                messages.push(json!({ "role": "assistant", "content": outcome.content.trim() }));
                messages.push(json!({ "role": "user", "content": SUBMIT_NUDGE }));
                continue;
            }
            let summary = outcome.content.trim().to_string();
            // 漏洞 B 修复：若最近一轮工具调用失败且未恢复（last_tool_error 仍 Some），
            // 即便模型产出总结性文本也判为未闭环，进入恢复链路（对齐「命令非 0→档A」契约）。
            let mut success = !summary.is_empty() && last_tool_error.is_none();
            // L0/L1 确定性校验（#9）：子任务声明了 success_criteria 时，无论模型是否自报成功，
            // 都必须通过文件/内容层面的客观校验，否则判为未闭环（进入恢复链路）。
            let mut verify_detail = String::new();
            let mut step_verified = false;
            let mut step_evidence = String::new();
            if success && !task.success_criteria.is_empty() {
                let result = verify_step(
                    &task,
                    ctx.workspace.as_deref(),
                    &changed_files,
                    &tool_outputs,
                    session_tool_outputs,
                );
                if !result.met {
                    // F2 修复（2026-09-27）：本步全程零工具调用、零文件落盘，且声明的判据
                    // 全部是「工具输出流/工具次数」类（本就无流可校验）时，纯文本回复以
                    // 模型自报为准判闭环，不再进入诊断重试白烧预算（v2 C1-3 实锤）。
                    let output_only_criteria = !task.success_criteria.is_empty()
                        && task.success_criteria.iter().all(|c| {
                            matches!(
                                c.check_type.to_lowercase().as_str(),
                                "stdout_contains" | "tool_output_contains" | "tool_uses_min"
                            )
                        });
                    if output_only_criteria && tool_outputs.is_empty() && changed_files.is_empty() {
                        success = true;
                        step_verified = false;
                        verify_detail = String::new();
                        step_evidence =
                            "纯文本回复（零工具调用、无文件产物），工具流类判据不适用，以模型自报为准"
                                .to_string();
                        tracing::info!(
                            "[agent] pipeline: 子任务 step={} 纯文本步骤按自报闭环（工具流类判据不适用）",
                            task.step
                        );
                    } else {
                        success = false;
                        verify_detail = result.details;
                        tracing::info!(
                            "[agent] pipeline: 子任务 step={} 客观校验未通过：{}",
                            task.step,
                            runtime::clip(&verify_detail, 200),
                        );
                    }
                } else {
                    // 客观校验通过 → 已验证（verifier 已确认至少一项客观证据）。
                    step_verified = result.verified;
                    step_evidence = result.evidence;
                }
            } else if success {
                // 成功但本步未声明任何 success_criteria → 无客观依据，标暂定。
                step_verified = false;
                step_evidence =
                    "步骤未声明 success_criteria，无客观依据，以模型自报为准".to_string();
            }
            tracing::info!(
                "[agent] pipeline: 子任务 step={} 闭环（总轮 {}，工具轮 {}）success={} 耗时={}ms summary={}",
                task.step,
                round,
                tool_iterations,
                success,
                t0.elapsed().as_millis(),
                runtime::clip(&summary, 200),
            );
            // 成功闭环 → 登记文件产物（图/工具驱动：优先 changed_files，其次 success_criteria.target，
            // 兜底 summary 文本推断并 warn）。L1 文件存在校验后写库 + 推前端画廊。
            let artifacts = if success {
                let success_targets: Vec<String> = task
                    .success_criteria
                    .iter()
                    .filter_map(|c| c.target.clone())
                    .filter(|t| !t.is_empty())
                    .collect();
                let sources = crate::agent::artifact::artifacts::ArtifactSources {
                    changed_files: &changed_files,
                    success_targets,
                };
                crate::agent::artifact::artifacts::register_artifacts(app, cfg, &task, &summary, &sources).await
            } else {
                Vec::new()
            };
            // 本步骤工具输出流并入会话累积（供后续步骤的「运行结果须包含 X」类校验复用）。
            if let Ok(mut prev) = session_tool_outputs.lock() {
                for o in &tool_outputs {
                    if !prev.contains(o) {
                        prev.push(o.clone());
                    }
                }
            }
            let final_summary = if summary.is_empty() {
                "子任务未产出有效结果（空响应）".to_string()
            } else if !success && !verify_detail.is_empty() {
                format!("校验未通过（{verify_detail}）：{summary}")
            } else if !success && last_tool_error.is_some() {
                format!(
                    "执行未闭环（最近工具错误：{}）：{summary}",
                    last_tool_error.clone().unwrap_or_default()
                )
            } else {
                summary
            };
            return (
                with_transcript(SubTaskOutput {
                    artifacts,
                    failed_command: last_failed_command.clone(),
                    risk_target,
                    verified: step_verified,
                    evidence: step_evidence,
                    ..SubTaskOutput::base(&task, final_summary, success, &changed_files, &read_files)
                }, messages.as_slice()),
                usage,
            );
        }

        // 工具轮：计入预算；超过上限且仍要调用工具 → 先跑客观校验兜底，再判定受阻。
        // （产物可能已生成，模型只是没发终态汇报、把预算花在反复验证上。真机实测 2026-09-18：
        // step2 在 pytest 全绿后第 9 轮被熔断误判失败 → 全自动模式带诊断重试 3 次，单次任务
        // 烧掉 210 万 input tokens。熔断先过 verifier：criteria 客观满足 → 按成功闭环，不再重试。）
        // B01·F-T6-03/11：本轮若全部是「本步已读过的 read_file」（执行时必命中短标记），
        // 不计入预算（上限 MAX_FREE_READ_ROUNDS）——实现步不再把预算烧在重读上。
        let predicted_free = round_is_free_read_round(&outcome, ctx);
        let (ti, fr) = advance_tool_budget(tool_iterations, free_read_rounds, predicted_free);
        tool_iterations = ti;
        free_read_rounds = fr;
        if tool_iterations > iter_budget {
            tracing::info!(
                "[agent] pipeline: 子任务 step={} 超过 {} 个工具轮仍未收敛（总轮 {}），先客观校验再判定",
                task.step, iter_budget, round,
            );
            // 超轮上限也把已产出输出并入会话累积，避免后续步骤因缺证据误判。
            if let Ok(mut prev) = session_tool_outputs.lock() {
                for o in &tool_outputs {
                    if !prev.contains(o) {
                        prev.push(o.clone());
                    }
                }
            }
            // 熔断客观校验兜底：criteria 存在且满足 → 按成功闭环（与正常闭环同一校验口径）。
            // 注意：这里是**引擎推断**的收口，`submitted=false`（base 默认），run_pipeline 会往
            // 台账记一条降级原因——产物在不等于模型认了这一步的账，整轮落 partial。
            if !task.success_criteria.is_empty() {
                let result = verify_step(
                    &task,
                    ctx.workspace.as_deref(),
                    &changed_files,
                    &tool_outputs,
                    session_tool_outputs,
                );
                if result.met {
                    // 弱/强验收分级（外部评审 D01/D04）：criteria 全为「存在性检查」时，
                    // 熔断收尾只能算「初核通过」——文件存在 ≠ 行为达标（实测 CLI 退出码
                    // 未改、pytest 有失败仍被记成功）。存在性验收的熔断步骤标暂定，
                    // 不得打「客观校验通过」；含行为级断言（command_succeeded/text_contains 等）
                    // 的步骤才可按已验证闭环。
                    let existence_only = task.success_criteria.iter().all(|c| {
                        let ct = c.check_type.to_lowercase();
                        matches!(ct.as_str(), "file_exists" | "file_nonempty" | "directory_exists")
                    });
                    let verified_flag = result.verified && !existence_only;
                    tracing::info!(
                        "[agent] pipeline: 子任务 step={} 超轮熔断收尾（验收级别={}）evidence={}",
                        task.step,
                        if existence_only { "存在性初核，暂定" } else { "行为级，已验证" },
                        runtime::clip(&result.evidence, 160),
                    );
                    // B01·F-T6-04：只读勘查步熔断收尾不登记产物（勘查不产出交付物）。
                    let artifacts = if task.read_only {
                        Vec::new()
                    } else {
                        let sources = crate::agent::artifact::artifacts::ArtifactSources {
                            changed_files: &changed_files,
                            success_targets: task
                                .success_criteria
                                .iter()
                                .filter_map(|c| c.target.clone())
                                .filter(|t| !t.is_empty())
                                .collect(),
                        };
                        crate::agent::artifact::artifacts::register_artifacts(
                            app, cfg, &task,
                            "（超轮熔断，客观校验通过）模型未发终态汇报，按产物客观校验闭环",
                            &sources,
                        )
                        .await
                    };
                    // 面向用户的 summary：不外泄「熔断/闭环」等内部机制术语；带步骤标题
                    // （回复聚合对无 target 步骤原文展示 summary，多步相同文案时用户无法区分）。
                    // 暂定级别必须显式披露「预算耗尽 + 建议人工复核」，禁止假绿。
                    // B01·F-T6-06：文案抽成纯函数 `circuit_breaker_summary`——
                    // 零改动分支禁止出现「产物初核通过」（机检钉住）。
                    let friendly = circuit_breaker_summary(&task, &changed_files, verified_flag);
                    return (
                        with_transcript(SubTaskOutput {
                            artifacts,
                            failed_command: last_failed_command.clone(),
                            verified: verified_flag,
                            evidence: if verified_flag {
                                format!("超轮收尾，行为级验收通过：{}", result.evidence)
                            } else {
                                format!(
                                    "超轮收尾，仅存在性初核（criteria 无行为级断言），暂定完成：{}",
                                    result.evidence
                                )
                            },
                            ..SubTaskOutput::base(&task, friendly, true, &changed_files, &read_files)
                        }, messages.as_slice()),
                        usage,
                    );
                }
            }
            // 熔断强制总结轮（K2 真机热修）：criteria 为空时客观校验无据可依，直接判失败
            // 会触发全自动接管重试 → 模型重蹈「纯检索不收敛」覆辙（真机实锤：知识库整理任务
            // 9 轮 30+ 次 kb_search 正文恒空 → 熔断 → 重跑 → 再循环）。此处追加一轮
            // 「禁止调用工具、立即基于已有资料输出最终结果」的强制总结：产出非空正文 →
            // 按暂定完成收尾（模型自主输出无法客观核验，标暂定并提示人工复核）。
            // Batch C（2026-09-23）：强制总结的诊断文本要能跨过本块进入统一 failed 返回，
            // 供修复型重试轮回灌——故声明在块外。
            let mut forced_diag: Option<String> = None;
            if task.success_criteria.is_empty() {
                messages.push(serde_json::json!({
                    "role": "user",
                    "content": "工具调用预算已用尽。禁止再调用任何工具。请立即基于以上已检索/执行得到的全部资料，输出本任务的最终整理结果（按任务要求组织，如要点列表），并注明信息来源与未确认的细节。"
                }));
                let forced = runtime::call_llm_stream(app, cfg, &messages, &[], cancel, None, None).await;
                match forced {
                    Ok(outcome) => {
                        usage.0 += outcome.usage.0;
                        usage.1 += outcome.usage.1;
                        let text = outcome.content.trim().to_string();
                        if text.chars().count() >= 10 {
                            let summary = runtime::clip(&text, 500);
                            // Batch C（2026-09-23）：本子任务发生过文件写入时，「暂定完成」会吞掉
                            // never 模式的自动诊断重试（C-H1 实测：只建骨架即被暂定完成收尾，
                            // 修复没动手）。语义修正：有文件写入 → 强制总结文本转为诊断上下文，
                            // 按失败进入修复型重试轮（预算 16）；零文件写入（纯检索/阅读）保持 K2 暂定完成语义。
                            // P-5（2026-09-24，S-J6 实测）：零写入但任务本身是修复类（标题/描述命中
                            // 修复信号）→ 零写入的「暂定完成」同样毫无依据（修复任务烧满预算连一行
                            // 都没改，必然未完成），同样让位。误伤面：检索类标题偶含关键词时多走
                            // 一轮修复重试（多花几分钟，终态仍由客观校验/熔断裁决，结果不会错）。
                            let repair_signal = looks_like_repair_task(&task);
                            if !changed_files.is_empty() || repair_signal {
                                tracing::warn!(
                                    "[agent] pipeline: 子任务 step={} 熔断强制总结但{}——暂定完成让位于修复型重试",
                                    task.step,
                                    if repair_signal && changed_files.is_empty() {
                                        "任务为修复类且零写入（暂定完成毫无依据）".to_string()
                                    } else {
                                        format!("已有 {} 个文件写入", changed_files.len())
                                    },
                                );
                                forced_diag = Some(summary);
                            } else {
                                tracing::info!(
                                    "[agent] pipeline: 子任务 step={} 熔断强制总结生效（{}字符），按暂定完成收尾",
                                    task.step,
                                    text.chars().count()
                                );
                                return (
                                with_transcript(SubTaskOutput {
                                    failed_command: last_failed_command.clone(),
                                    evidence: "预算耗尽强制总结：模型基于已检索资料自主输出（暂定完成，建议人工复核）".into(),
                                    ..SubTaskOutput::base(&task, summary, true, &changed_files, &read_files)
                                }, messages.as_slice()),
                                usage,
                            );
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!("[agent] pipeline: 子任务 step={} 熔断强制总结调用失败：{e}", task.step);
                    }
                }
            }
            return (
                with_transcript(SubTaskOutput {
                    failed_command: last_failed_command.clone(),
                    ..SubTaskOutput::base(&task, format!(
                        "子任务超过 {} 轮工具调用仍未闭环{}{}",
                        iter_budget,
                        last_tool_error
                            .as_ref()
                            .map(|e| format!("；最近错误：{}", e.chars().take(300).collect::<String>()))
                            .unwrap_or_default(),
                        forced_diag
                            .as_ref()
                            .map(|s| format!("；强制总结诊断（作为修复方向，勿重蹈覆辙）：{}", s))
                            .unwrap_or_default(),
                    ), false, &changed_files, &read_files)
                }, messages.as_slice()),
                usage,
            );
        }

        // 把模型在决定调用工具之前的「真实推理/规划」推送给前端思考面板
        // （reasoning 为 DeepSeek 风格独立思考字段；content 多为规划/分析短文）。
        // #20260918011：增量已在 call_llm_stream 回调中逐批推送（layer=exec, done=false），
        // 这里只补 done=true 收尾标记（空文本，前端按层闭合该思考块）。
        let reasoning_trim = outcome.reasoning.trim().to_string();
        if !reasoning_trim.is_empty() {
            events::emit_thinking_chunk(app, "", true, "exec");
        }
        let content_trim = outcome.content.trim().to_string();
        if !content_trim.is_empty() {
            events::emit_status(app, &content_trim);
        }

        // 执行本轮全部工具调用（复用与全局循环同源的工具执行轮）。
        let stats = runtime::run_tool_calls_round(
            app,
            registry,
            ctx,
            approval,
            cfg,
            &mut messages,
            &outcome,
            task.step,
        )
        .await;
        // B01 观测：预测为免预算轮、执行后却发现整轮并不干净（有错误 / 混入了其他工具）
        // ⇒ 记偏差。方向已保守（预算照收），只留观测面。
        if stats.cache_hit_only {
            tracing::info!(
                "[agent] pipeline: 子任务 step={} 第 {} 轮确认为纯缓存命中读（免预算轮 {}/{}）",
                task.step, round, free_read_rounds, MAX_FREE_READ_ROUNDS
            );
        } else if predicted_free {
            tracing::info!(
                "[agent] pipeline: 子任务 step={} 第 {} 轮预测免预算未兑现（执行后混入失败或其他工具），预算照收",
                task.step, round
            );
        }
        // M1-B：审批通道被撤走（用户点停止 / 成员 run 结束）时，本步不是"失败"也不是"被跳过"，
        // 而是整条流水线按取消收口。若不在此处短路，这一步会进 `failures` → 弹恢复卡追问
        // 一个已经按了停止的用户，并把台账降级原因写成"跳过了一步"。
        if stats.cancelled {
            tracing::info!("[agent] pipeline: 步骤 {} 因取消（审批通道撤销）收口", task.step);
            return (
                with_transcript(SubTaskOutput {
                    cancelled: true,
                    failed_command: last_failed_command.clone(),
                    ..SubTaskOutput::base(&task, "任务已被用户取消".to_string(), false, &changed_files, &read_files)
                }, messages.as_slice()),
                usage,
            );
        }
        // 采集本轮最后的工具错误，供恢复面板回显真实受阻原因（问题一：弹窗给原因）。
        if let Some(e) = stats.last_error.clone() {
            last_tool_error = Some(e);
        }
        // 采集本轮最后失败的命令文本，供恢复面板回显现场。
        if let Some(c) = stats.last_failed_command.clone() {
            last_failed_command = Some(c);
        }
        // 采集"这一轮动过危险位置"的既成事实：命中过就一直算命中，不因后续成功轮清空
        // （与 changed_files 同一口径）。恢复分档用它而不是失败文本里的关键词。
        if stats.risk_target {
            risk_target = true;
        }
        // 采集本轮文件变更类工具触碰过的路径（2b-2 接管面板「已改文件」区；改动是既成事实，不因后续成功轮清空）。
        for p in &stats.changed_files {
            if !changed_files.contains(p) {
                changed_files.push(p.clone());
            }
        }
        // 采集本轮文件读取类工具触碰过的路径（阶段二图驱动 Read 边；读取是既成事实，不因后续成功轮清空）。
        for p in &stats.read_files {
            if !read_files.contains(p) {
                read_files.push(p.clone());
            }
        }
        // 采集本轮运行类工具的结构化结果（含退出码）：drain 共享槽，避免跨轮重复累积。
        // 退出码是 verifier `command_succeeded` 的通用判定真相源，stdout 仍供 stdout_contains 精确子串匹配。
        if let Ok(mut g) = ctx.run_outcomes.lock() {
            for o in g.drain(..) {
                if !tool_outputs.iter().any(|x| x.output == o.output) {
                    tool_outputs.push(o);
                }
            }
        }

        // ── M1-A「提交即收口」：本步终态由 `native__submit_step_result` 决定。
        // 一旦读到提交，就不再往下猜——不进入连续错误熔断、不消耗剩余轮次预算，
        // 也不让引擎替模型改判（引擎推断终态是这一项要治的病根）。
        if let Some(sub) = drain_submit(&submit_slot) {
            // 证据轴：客观校验只回答「这个终态有多少客观 backing」，不改写提交进来的终态。
            let verification = if sub.state == step_state::DONE && !task.success_criteria.is_empty() {
                Some(verify_step(
                    &task,
                    ctx.workspace.as_deref(),
                    &changed_files,
                    &tool_outputs,
                    session_tool_outputs,
                ))
            } else {
                None
            };
            // 提交 done 却被自己声明的判据打脸 → 催一次（给一次修复重提的机会，不拉扯）。
            if let Some(v) = verification.as_ref().filter(|v| !v.met) {
                if submit_nudges < MAX_SUBMIT_NUDGES {
                    submit_nudges += 1;
                    tracing::info!(
                        "[agent] pipeline: 子任务 step={} 提交 done 但客观判据未过，催一次重提：{}",
                        task.step,
                        runtime::clip(&v.details, 200)
                    );
                    messages.push(json!({
                        "role": "user",
                        "content": format!(
                            "{SUBMIT_NUDGE}\n\n你刚提交的 done 未通过本步声明的客观判据：{}\n请补齐产物后重新提交 done，或如实提交 blocked / failed 并写明原因。",
                            runtime::clip(&v.details, 400)
                        )
                    }));
                    continue;
                }
            }
            let done = sub.state == step_state::DONE;
            // B01·F-T6-04：recon（只读勘查步专用收口）同样是合法终态——步骤照常闭环、
            // 拓扑放行后续步，但不登记产物、不做客观校验（勘查没有交付物可验）。
            let recon = sub.state == step_state::RECON;
            let closed_ok = done || recon;
            // verified / evidence 只由客观校验决定；无判据时如实写「无客观依据」，不假装已验证。
            let (verified, evidence) = if recon {
                (false, sub.evidence.clone())
            } else {
                match verification.as_ref() {
                    Some(v) if v.met => (v.verified, v.evidence.clone()),
                    Some(v) => (
                        false,
                        format!(
                            "模型提交终态 {}，但本步声明的客观判据未通过：{}",
                            sub.state,
                            runtime::clip(&v.details, 300)
                        ),
                    ),
                    None if done => (
                        false,
                        "本步终态由模型提交（done），未声明 success_criteria，无客观依据".to_string(),
                    ),
                    None => (false, sub.evidence.clone()),
                }
            };
            let summary = if sub.evidence.trim().is_empty() || !done {
                sub.summary.clone()
            } else {
                format!("{}（证据：{}）", sub.summary, sub.evidence)
            };
            tracing::info!(
                "[agent] pipeline: 子任务 step={} 提交收口 state={} 总轮 {} 工具轮 {} verified={}",
                task.step, sub.state, round, tool_iterations, verified
            );
            // done → 登记文件产物（与文本收口同一口径：优先 changed_files，其次 success_criteria.target）。
            // B01·F-T6-04：recon 收口与只读步骤一律不登记（勘查不产出交付物）。
            let artifacts = if done && !task.read_only {
                let sources = crate::agent::artifact::artifacts::ArtifactSources {
                    changed_files: &changed_files,
                    success_targets: task
                        .success_criteria
                        .iter()
                        .filter_map(|c| c.target.clone())
                        .filter(|t| !t.is_empty())
                        .collect(),
                };
                crate::agent::artifact::artifacts::register_artifacts(
                    app, cfg, &task, &sub.summary, &sources,
                )
                .await
            } else {
                Vec::new()
            };
            // 本步骤工具输出流并入会话累积（供后续步骤的「运行结果须包含 X」类校验复用）。
            if let Ok(mut prev) = session_tool_outputs.lock() {
                for o in &tool_outputs {
                    if !prev.contains(o) {
                        prev.push(o.clone());
                    }
                }
            }
            return (
                with_transcript(SubTaskOutput {
                    artifacts,
                    failed_command: if closed_ok { None } else { last_failed_command.clone() },
                    risk_target,
                    verified,
                    evidence,
                    submitted: true,
                    ..SubTaskOutput::base(&task, summary, closed_ok, &changed_files, &read_files)
                }, messages.as_slice()),
                usage,
            );
        }

        // 在-flight 上下文压缩：保留最近 2 条 tool 结果完整，更早的压缩为单行摘要，
        // 抑制微 ReAct 长链路上每轮回填的全量工具报文持续撑大 input token。
        // 短任务（≤2 条 tool 结果）不触发，零影响；仅长链路受益。
        compress_in_flight_tool_results(&mut messages, 2);

        // 连续错误即时拦截：连续 2 轮工具全失败即判定子任务受阻。
        if stats.had_success {
            consecutive_errors = 0;
            // 漏洞 B 配套：本轮工具调用全部成功（无失败），说明之前某轮的临时错误已恢复，
            // 清空 last_tool_error，避免终态轮 line 938 `&& last_tool_error.is_none()` 误杀正常任务。
            if !stats.had_error {
                last_tool_error = None;
                last_failed_command = None;
            }
        } else if stats.had_error {
            consecutive_errors += 1;
        }
        if consecutive_errors >= MAX_SUBTASK_CONSECUTIVE_ERRORS {
            tracing::info!(
                "[agent] pipeline: 子任务 step={} 连续 {} 轮工具全失败，判定受阻",
                task.step, consecutive_errors,
            );
            return (
                with_transcript(SubTaskOutput {
                    failed_command: last_failed_command.clone(),
                    ..SubTaskOutput::base(&task, format!(
                        "连续 {} 轮工具调用全部失败，子任务受阻{}",
                        consecutive_errors,
                        last_tool_error
                            .as_ref()
                            .map(|e| format!("；最近错误：{}", e.chars().take(300).collect::<String>()))
                            .unwrap_or_default(),
                    ), false, &changed_files, &read_files)
                }, messages.as_slice()),
                usage,
            );
        }
    }
}

/// 在-flight 上下文压缩：保留最近 `keep_recent_full` 条 tool 结果完整，
/// 更早的 tool 结果内容替换为单行摘要（仍保留 `tool_call_id` 以维持配对不变量），
/// 避免微 ReAct 长链路上每轮回填的全量工具报文持续撑大 input token。
///
/// 设计要点：只压缩「内容」，绝不删除 tool 消息本身——否则会破坏
/// assistant(tool_calls) ↔ tool result 的配对（网关拒绝 HTTP 400）。
/// 配对完整性仍由 `runtime::sanitize_message_sequence` 在发送前兜底。
fn compress_in_flight_tool_results(messages: &mut Vec<Value>, keep_recent_full: usize) {
    let mut tool_idxs: Vec<usize> = Vec::new();
    for (i, m) in messages.iter().enumerate() {
        if m.get("role").and_then(|v| v.as_str()) == Some("tool") {
            tool_idxs.push(i);
        }
    }
    if tool_idxs.len() <= keep_recent_full {
        return;
    }
    let to_compress: Vec<usize> = tool_idxs[..tool_idxs.len() - keep_recent_full].to_vec();
    for i in to_compress {
        let content = match messages[i].get("content").and_then(|v| v.as_str()) {
            Some(c) if c.chars().count() > 240 => c.to_string(),
            _ => continue,
        };
        let summary = content.chars().take(200).collect::<String>();
        let call_id = messages[i]
            .get("tool_call_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        messages[i] = json!({
            "role": "tool",
            "tool_call_id": call_id,
            "content": format!(
                "[工具结果已压缩为摘要，原长 {} 字符] {}…",
                content.chars().count(),
                summary
            )
        });
    }
}

/// 极简时间戳（毫秒）。
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod f014_tests {
    use super::*;
    use crate::agent::types::{PlanDAG, PlanSubTask};

    fn dag2() -> PlanDAG {
        PlanDAG {
            goal_summary: "test".into(),
            tasks: vec![
                PlanSubTask {
                    step: 1,
                    task_id: "t1".into(),
                    title: "step 1".into(),
                    description: String::new(),
                    success_criteria: vec![],
                    depends_on: vec![],
                    read_only: false,
                },
                PlanSubTask {
                    step: 2,
                    task_id: "t2".into(),
                    title: "step 2".into(),
                    description: String::new(),
                    success_criteria: vec![],
                    depends_on: vec!["t1".into()],
                    read_only: false,
                },
            ],
        }
    }

    fn node_by_task(g: &KnowledgeGraph, sid: &str, task_id: &str) -> String {
        g.session_tasks(sid)
            .iter()
            .find(|n| n.props.get("taskId").and_then(|v| v.as_str()) == Some(task_id))
            .map(|n| n.id.clone())
            .unwrap()
    }

    /// F014：批内混入不存在/非任务节点时不再 panic——真实任务进入对齐对并标 running，
    /// 异常节点被剔除（不存在的节点 update_node 为 no-op，不新建）。
    #[test]
    fn prepare_batch_skips_anomalous_nodes_without_panic() {
        let mut g = KnowledgeGraph::open(None).unwrap();
        let sid = "s-f014";
        g.plan_to_graph(&dag2(), sid, "run-f014");
        let t1 = node_by_task(&g, sid, "t1");
        let t2 = node_by_task(&g, sid, "t2");

        let pairs = prepare_batch(&mut g, &[t1.clone(), "ghost-node".into(), t2.clone()]);
        let ids: Vec<&str> = pairs.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, vec![t1.as_str(), t2.as_str()], "异常节点被剔除，真实任务顺序保持");

        // 真实任务标记 running（与原逐个标记行为一致）
        for id in [&t1, &t2] {
            assert_eq!(
                g.get_node(id).unwrap().props.get("status").and_then(|v| v.as_str()),
                Some("running")
            );
        }
        // 不存在的节点：update_node no-op，不新建（graph 无副作用）
        assert!(g.get_node("ghost-node").is_none());
    }

    /* ---------------- T1③：同因签名换源（动作，不是散文） ---------------- */

    fn probe_task() -> PlanSubTask {
        PlanSubTask {
            step: 1,
            task_id: "t1".into(),
            title: "跑测试".into(),
            description: String::new(),
            success_criteria: vec![],
            depends_on: vec![],
            read_only: false,
        }
    }

    /// **反例锚 A**：同一动作 + 不同措辞 ⇒ 仍判同因。
    /// 修前签名取摘要前 120 字符，模型换个说法就判"不同因"，止损失效、成倍空烧。
    #[test]
    fn same_command_different_prose_is_still_same_cause() {
        let mut a = SubTaskOutput::base(&probe_task(), "权限不足，无法继续", false, &[], &[]);
        a.failed_command = Some("pytest tests/test_pay.py".into());
        let mut b = SubTaskOutput::base(
            &probe_task(),
            "啊，运行失败了，报告说是 Permission denied 呢",
            false,
            &[],
            &[],
        );
        b.failed_command = Some("  pytest    tests/test_pay.py ".into());
        assert_eq!(fail_sig(&a), fail_sig(&b), "命令一致就该同因——摘要措辞不得参与判定");
        assert!(fail_sig(&a).starts_with("cmd:"));
    }

    /// **反例锚 B（要能给出不同答案）**：不同动作 + 完全相同措辞 ⇒ 必须判不同因。
    /// 修前两者签名相同 ⇒ 第二次失败直接被"同因止损"跳过，等于把还有救的步骤判死。
    #[test]
    fn different_command_with_identical_prose_is_not_same_cause() {
        let mut a = SubTaskOutput::base(&probe_task(), "命令执行失败", false, &[], &[]);
        a.failed_command = Some("pytest tests/test_pay.py".into());
        let mut b = SubTaskOutput::base(&probe_task(), "命令执行失败", false, &[], &[]);
        b.failed_command = Some("pytest tests/test_refund.py".into());
        assert_ne!(fail_sig(&a), fail_sig(&b), "动作不同而文字相同，绝不能止损跳过");
    }

    /// 只有"本轮没有失败工具"时才回退摘要，且带 `ans:` 前缀与命令类签名物理隔离。
    #[test]
    fn prose_fallback_is_namespaced_away_from_command_signatures() {
        let a = SubTaskOutput::base(&probe_task(), "模型自称已完成但产物缺失", false, &[], &[]);
        let sig = fail_sig(&a);
        assert!(sig.starts_with("ans:"), "{sig}");
        let mut b = SubTaskOutput::base(&probe_task(), "模型自称已完成但产物缺失", false, &[], &[]);
        b.failed_command = Some("模型自称已完成但产物缺失".into());
        assert_ne!(sig, fail_sig(&b), "同一串文字落在动作位与文字位，签名必须不同");
    }

    /// **防复发机检（T5-c · 修 P6）**：`run_subtask` 的每条出口都必须交出本步逐条消息。
    ///
    /// 拦的是这类事：有人新增一条 `return (SubTaskOutput { ... }, usage)`（新取消分支、
    /// 新错误形态、预算改档…）却忘了包 `with_transcript`。症状不是编译错、不是运行报错，
    /// 而是**那一步的 transcript 静默为空**——正好复现 P6 原本的形态："看着像落盘了，
    /// 其实还是空地"。所以既逐条对齐、又把出口总数钉死。
    #[test]
    fn every_subtask_exit_carries_its_transcript() {
        let src = include_str!("pipeline.rs");
        let start = src.find("async fn run_subtask(").expect("run_subtask 找不到了");
        // 函数体到第一个「顶格右花括号」为止（本文件的顶层函数都是这个写法）。
        let end = start + src[start..].find("\n}").expect("run_subtask 的结束括号找不到");
        // 本文件混用过换行风格：先归一化再数，否则判据会扫到 0 条——
        // 红在「自己写错」而不是红在「代码有洞」，是最坏的一种红。
        let body = src[start..end].replace("\r\n", "\n");
        let exits = body.matches("return (\n").count();
        let wrapped = body.matches("with_transcript(SubTaskOutput {").count();
        assert!(exits > 0, "一条出口都没扫到——扫描窗口算错了，这条判据已经失效");
        assert_eq!(
            wrapped, exits,
            "run_subtask 有 {exits} 条 `return (SubTaskOutput …)` 出口，只有 {wrapped} 条交出逐条消息（P6 会换个地方复发：那一步的 transcript 静默为空）"
        );
        // 出口总数钉死（T5-c 实测 13 条）：新增出口时这里必须跟着改，
        // 改的时候就会被迫看见"这条出口要不要带上报文"这个问题。
        assert_eq!(
            exits, 13,
            "run_subtask 的出口条数变了（钉的是 13）——新分支要么交出报文，要么显式说明为什么不带"
        );
    }

}

#[cfg(test)]
mod b01_zero_change_tests {
    use super::*;
    use crate::agent::types::{PlanDAG, PlanSubTask};

    fn task(step: usize, id: &str, read_only: bool) -> PlanSubTask {
        PlanSubTask {
            step,
            task_id: id.into(),
            title: format!("step {id}"),
            description: String::new(),
            success_criteria: vec![],
            depends_on: vec![],
            read_only,
        }
    }

    fn plan_with(tasks: Vec<PlanSubTask>) -> PlanDAG {
        PlanDAG {
            goal_summary: "b01".into(),
            tasks,
        }
    }

    /// B01 类 D/E 机检 `zero_change_write_step_never_closes_done`（pipeline 侧）：
    /// 写类步骤存在 + 全部改动都是引擎内部文件 ⇒ 判零交付；
    /// 有业务文件改动 ⇒ 不判；纯只读计划 ⇒ 不判。
    /// 反向验证：把 `.wd_mem` 从内部路径清单去掉，第一条断言即红（recon.md 冒充交付）。
    #[test]
    fn zero_change_write_steps_yield_no_effective_change() {
        let mut g = KnowledgeGraph::open(None).unwrap();
        let sid = "s-b01";
        g.plan_to_graph(
            &plan_with(vec![task(1, "t1", true), task(2, "t2", false)]),
            sid,
            "run-b01",
        );
        // 只有 .wd_mem 记忆区改动（C2-1 现场：唯一产物是 recon.md）⇒ 零交付。
        let zero = detect_zero_change(&g, sid, &[".wd_mem/recon.md".to_string()]);
        assert!(zero.is_some(), "写类步骤零业务改动必须判零交付");
        let detail = zero.unwrap();
        assert!(
            detail.contains('1') && detail.contains("写类步骤"),
            "结论文本须点名写类步骤数，实际：{detail}"
        );
        // 完全零改动 ⇒ 同样判零交付。
        assert!(detect_zero_change(&g, sid, &[]).is_some());
        // 有业务文件改动 ⇒ 不判（走原有终态判据）。
        assert!(detect_zero_change(&g, sid, &["src/main.rs".to_string()]).is_none());
        // Windows 反斜杠路径的 .wd_mem 同样不算业务交付。
        assert!(detect_zero_change(&g, sid, &[".wd_mem\\sessions\\a.md".to_string()]).is_some());

        // 纯只读计划（勘查本来就不产出业务文件）⇒ 不判。
        let mut g2 = KnowledgeGraph::open(None).unwrap();
        g2.plan_to_graph(&plan_with(vec![task(1, "r1", true)]), sid, "run-b01-2");
        assert!(detect_zero_change(&g2, sid, &[".wd_mem/recon.md".to_string()]).is_none());
        assert!(detect_zero_change(&g2, sid, &[]).is_none());

        // 反向：内部路径清单失效（.wd_mem 被当业务文件）⇒ 判据失去辨别力。
        assert!(
            is_engine_internal_path(".wd_mem/recon.md"),
            "内部路径判据失效——F-T6-02 的 recon.md 冒充交付会复发"
        );
    }

    /// B01·F-T6-06 机检：零改动时的熔断文案禁止出现「产物初核通过」
    /// （反向验证：把旧文案"产物初核通过，但未经行为级验收"改回去，第一条断言即红）。
    #[test]
    fn circuit_breaker_summary_zero_change_never_claims_verified() {
        let t = task(1, "t1", false);
        // 空 criteria + 零改动（K2 强制总结前的原始形态）。
        let s1 = circuit_breaker_summary(&t, &[], false);
        assert!(
            !s1.contains("初核通过") && !s1.contains("核验无误"),
            "零改动文案不得声称产物通过，实际：{s1}"
        );
        assert!(s1.contains("没有产出任何文件改动"), "零改动文案必须直说，实际：{s1}");
        // 有 criteria（全是存在性检查、target 指向已存在的待改文件）+ 零改动。
        let mut t2 = task(1, "t1", false);
        t2.success_criteria = vec![crate::agent::types::SuccessCriterion {
            check_type: "file_exists".into(),
            target: Some("src/main.rs".into()),
            value: None,
            threshold: None,
        }];
        let s2 = circuit_breaker_summary(&t2, &[], true);
        assert!(
            !s2.contains("初核通过") && !s2.contains("核验无误"),
            "零改动（verified_flag=true）同样不得声称产物通过，实际：{s2}"
        );
        // 有改动时维持原两档文案。
        let s3 = circuit_breaker_summary(&t, &["out/report.md".to_string()], false);
        assert!(s3.contains("初核通过"), "有改动 + 非行为级 ⇒ 初核通过文案保留");
        assert!(s3.contains("report.md"), "有改动文案必须点名产物");
    }

    /// B01 类 C 机检的预算侧：纯缓存命中轮不消耗工具轮预算（上限 MAX_FREE_READ_ROUNDS），
    /// 非命中轮照常计数。反向验证：把 round_is_free 恒传 false，第一次断言即红。
    #[test]
    fn free_read_rounds_do_not_consume_budget() {
        // 命中轮不计数。
        let (ti, fr) = advance_tool_budget(5, 0, true);
        assert_eq!((ti, fr), (5, 1), "免预算轮不得消耗工具轮计数");
        // 连续命中到上限后恢复计数。
        let (ti, fr) = advance_tool_budget(5, MAX_FREE_READ_ROUNDS, true);
        assert_eq!((ti, fr), (6, MAX_FREE_READ_ROUNDS), "超上限的命中轮必须恢复计数");
        // 非命中轮照常计数（行为与改动前一致）。
        let (ti, fr) = advance_tool_budget(5, 0, false);
        assert_eq!((ti, fr), (6, 0), "普通轮必须照常消耗预算");
    }

    /// B01·F-T6-04：只读勘查步不进"完成步数"（类 D 机检的统计口径侧）。
    /// readOnly 属性由 run_pipeline 成功分支写进节点（见该分支的机检依赖），
    /// 这里钉聚合口径：completed + readOnly=true ⇒ 不算交付完成。
    #[test]
    fn read_only_steps_do_not_count_as_delivered() {
        let mut g = KnowledgeGraph::open(None).unwrap();
        let sid = "s-b01-3";
        g.plan_to_graph(
            &plan_with(vec![task(1, "t1", true), task(2, "t2", false)]),
            sid,
            "run-b01-3",
        );
        let t1 = g
            .session_tasks(sid)
            .iter()
            .find(|n| n.props.get("taskId").and_then(|v| v.as_str()) == Some("t1"))
            .unwrap()
            .id
            .clone();
        let t2 = g
            .session_tasks(sid)
            .iter()
            .find(|n| n.props.get("taskId").and_then(|v| v.as_str()) == Some("t2"))
            .unwrap()
            .id
            .clone();
        // 模拟 run_pipeline 成功分支的落图（两步都 completed，readOnly 属性随 plan）。
        g.update_node(&t1, serde_json::json!({ "status": "completed", "readOnly": true }));
        g.update_node(&t2, serde_json::json!({ "status": "completed", "readOnly": false }));
        let real_ok = g
            .session_tasks(sid)
            .iter()
            .filter(|n| {
                let s = n.props.get("status").and_then(|v| v.as_str()).unwrap_or("");
                let skipped = n.props.get("skipped").and_then(|v| v.as_bool()).unwrap_or(false);
                let ro = n.props.get("readOnly").and_then(|v| v.as_bool()).unwrap_or(false);
                s == "completed" && !skipped && !ro
            })
            .count();
        assert_eq!(real_ok, 1, "只读勘查步不得计入完成步数（1 写类 + 1 只读 ⇒ real_ok=1）");
    }
}
