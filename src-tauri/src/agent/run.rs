//! 运行实体（AgentStudio 升级 M0 · 支柱一「运行身份」）。
//!
//! 一次运行从此是一个有身份、有状态机、可回看的对象，而不是散在内存桶里等终态才落盘的日志。
//! 表结构见 `src/assets/sql/init.sql` 的 `agent_run` / `agent_run_asset_pin`（schema v42）。
//!
//! 修掉的根因（方案 §2 #2/#3/#4）：
//!  - 旧实现只有 `agent_run_trace`，且由 `emit_task_done` 在**终态**才写盘——卡在审批、
//!    崩溃、被强杀的运行库里一行都没有，"昨天那次卡在哪一步"物理上无法回答；
//!  - 前端 `RunDagCanvas` / `DecisionCenter` 已在演"一次运行"，但 `runtimeStore` 里没有
//!    runId，面板状态全在内存，切走即丢。
//!
//! 分工：本表是「运行的身份与状态机」（起播即建档，全程 UPDATE）；
//! `agent_run_trace` 仍是「事件流归档」（终态才写，可能因崩溃而缺席，由 `trace_persisted` 区分）。
//!
//! 写侧只在本模块（引擎内部表，符合 `.workspace/.norms/backend.md` 数据访问分工）；
//! 读侧前端经 `src/core/mapper/run-mapper.ts`。
//!
//! 建档失败**不打断运行**：运行身份属观测面，不能因为观测面写库失败就让用户的正事干不成。
//! 故对外函数一律吞掉 DB 错误只记 warn（与 `events::persist_finished_trace` 同一口径）；
//! 可测核心 `*_in` 返回 Result 供单测断言。

use sqlx::Row;
use tauri::AppHandle;
use tauri::Manager;

use crate::agent::types::AgentRuntimeConfig;

/// 运行状态（状态机取值）。
pub mod status {
    pub const RUNNING: &str = "running";
    pub const SUCCEEDED: &str = "succeeded";
    /// 跑完了，但有步骤被跳过或未获授权——"成功"这个词在这里是打折的（M1-3）。
    pub const PARTIAL: &str = "partial";
    pub const FAILED: &str = "failed";
    pub const CANCELLED: &str = "cancelled";
    /// 受阻：上一进程遗留的 running（进程被杀/崩溃/断电），启动清扫时收敛而来。
    pub const BLOCKED: &str = "blocked";
    /// 等待用户点头。M1「模式与审批」接入决策中枢后置位，M0 仅声明不产生。
    pub const AWAITING_DECISION: &str = "awaiting_decision";
}

/// 终态原因码（可统计归因，与 `error` 的人读文本分开）。
pub mod reason {
    pub const DONE: &str = "done";
    /// 有步骤被跳过/未获授权（对应 status::PARTIAL）。
    pub const COMPLETED_WITH_SKIPS: &str = "completed_with_skips";
    pub const USER_CANCEL: &str = "user_cancel";
    pub const RUN_BUDGET_EXHAUSTED: &str = "run_budget_exhausted";
    pub const PANIC: &str = "panic";
    pub const LLM_ERROR: &str = "llm_error";
    /// 上一进程遗留的半终态运行被启动清扫收敛（对应 status::BLOCKED）。
    /// 过去只在清扫 SQL 里写字面量，词汇表就不是唯一源：加档时会漏掉这条对外可见的原因码。
    pub const ORPHANED: &str = "orphaned";
    /// T2 活体检查未通过（工程构建不了 / 测试不绿），对应 `status::FAILED`。
    /// 与 `COMPLETED_WITH_SKIPS` 分开的理由：那条是"跑完了但有步骤打折"，
    /// 这条是"跑完了，可项目已经不活了"——后者不能说"这次交付能用"。
    pub const HEALTH_FAILED: &str = "health_failed";
}

/// 半终态清单 SQL 片段（终态 CAS 与启动清扫共用）。
/// 从常量拼，不让状态名在多处 SQL 字面量里各自漂移——改一个忘另一个是这类状态机最常见的 bug。
fn semi_terminal_in_clause() -> String {
    format!("('{}','{}')", status::RUNNING, status::AWAITING_DECISION)
}

/// 资产快照类型（`agent_run_asset_pin.kind`）。
pub mod pin_kind {
    pub const ROLE: &str = "role";
    pub const SKILL: &str = "skill";
    pub const MCP_SERVER: &str = "mcp_server";
    pub const MCP_TOOL: &str = "mcp_tool";
    pub const PLUGIN: &str = "plugin";
    pub const KNOWLEDGE: &str = "knowledge";
    pub const SERVER: &str = "server";
    /// M2：起播时装载进系统提示的规矩文件（全局层 / 子目录层），ref_id 是路径、digest 是正文摘要。
    pub const RULE: &str = "rule";
}

pub(crate) fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 内容摘要：SHA-256 前 16 位十六进制。
/// M0 用它判"定义变没变"（角色正文 / 技能正文 / 插件脚本）；
/// M2 起 `role` 这一行改记版本号（`definition::ensure_revision`），技能/插件仍用本函数。
pub(crate) fn digest_of(text: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(text.as_bytes());
    hex::encode(&h.finalize()[..8])
}

/// 起播建档入参。
pub struct OpenRun<'a> {
    pub run_id: &'a str,
    pub agent_id: &'a str,
    pub session_id: Option<&'a str>,
    pub round_id: Option<&'a str>,
}

/// 一条资产快照。
struct Pin {
    kind: &'static str,
    ref_id: String,
    ref_name: Option<String>,
    digest: Option<String>,
}

/// 角色定义的快照输入（名字 + **版本号**）。
///
/// 版本号从哪来：`definition::ensure_revision` 按**落库那一份定义**导出的聚合文档算指纹，
/// 与当前最新版比对后给出 `v{N}`（M2 之前这一列放的是 `system_prompt` 的 16 位摘要）。
///
/// 为什么不能用 `cfg.system_prompt` 算指纹（M0 立下的铁律，换成版本号后依然适用于文档导出）：
/// `load_config` 会在 `agent_info.system_prompt` 之上追加产物契约、能力大纲等**每轮都不同**
/// 的内容（config_loader.rs:591 起）。拿装配后的文本做版本判据，同一个角色连跑两轮就是
/// 两个版本——"定义变没变"永远读不出来（真机反例：fc504951… → 2122ed65…，而定义没动过）。
struct RoleSnapshot<'a> {
    name: Option<&'a str>,
    version: Option<&'a str>,
}

/// 从运行配置采集本次实际挂载的能力清单（提示与能力同源——没注册进工具面的就不钉）。
///
/// 注意取的是 `cfg` 而不是 `agent_*_ref` 表：配置是"这一轮真正生效"的那份，
/// 含前端当轮启停开关（`enabled_skill_ids` / `disabled_mcp_ids` 等）过滤后的结果。
/// 钉错源会让归因指向用户当时的数据库状态而非实际执行状态。
fn collect_pins(cfg: &AgentRuntimeConfig, role: RoleSnapshot<'_>) -> Vec<Pin> {
    let mut pins = Vec::new();
    pins.push(Pin {
        kind: pin_kind::ROLE,
        ref_id: cfg.agent_id.clone(),
        ref_name: role.name.map(str::to_string),
        digest: role.version.map(str::to_string),
    });
    for s in &cfg.skill_tools {
        pins.push(Pin {
            kind: pin_kind::SKILL,
            ref_id: s.skill_id.clone(),
            ref_name: Some(s.skill_name.clone()),
            digest: Some(digest_of(&s.skill_markdown)),
        });
    }
    // MCP 记两层：服务（连接面，端点变了就是能力变了）+ 工具（调用面）。
    let mut server_seen: std::collections::HashSet<String> = Default::default();
    for t in &cfg.mcp_tools {
        if server_seen.insert(t.mcp_id.clone()) {
            pins.push(Pin {
                kind: pin_kind::MCP_SERVER,
                ref_id: t.mcp_id.clone(),
                ref_name: Some(t.endpoint_url.clone()),
                digest: Some(digest_of(&t.protocol_type)),
            });
        }
        pins.push(Pin {
            kind: pin_kind::MCP_TOOL,
            ref_id: t.tool_name.clone(),
            ref_name: Some(t.description.clone()),
            digest: None,
        });
    }
    for p in &cfg.plugin_tools {
        pins.push(Pin {
            kind: pin_kind::PLUGIN,
            ref_id: p.plugin_id.clone(),
            ref_name: Some(p.name.clone()),
            digest: Some(digest_of(&p.script_content)),
        });
    }
    for kb in &cfg.kb_ids {
        pins.push(Pin {
            kind: pin_kind::KNOWLEDGE,
            ref_id: kb.clone(),
            ref_name: None,
            digest: None,
        });
    }
    for sv in &cfg.server_bindings {
        pins.push(Pin {
            kind: pin_kind::SERVER,
            ref_id: sv.server_id.clone(),
            ref_name: Some(sv.name.clone()),
            digest: None,
        });
    }
    // M2 三层指令：规矩文件也当资产钉。没有这一条，"那次运行到底吃了哪几份规矩"
    // 就只能靠猜——分层装载是行为差异的来源，归因链不能断在这里。
    for r in &cfg.rule_sources {
        pins.push(Pin {
            kind: pin_kind::RULE,
            ref_id: r.path.clone(),
            ref_name: Some(r.layer.clone()),
            digest: Some(r.digest.clone()),
        });
    }
    pins
}

/// 起播建档可测核心：插入 running 行（`INSERT OR REPLACE` 让重复建档幂等——
/// 同一 run_id 只会来自同一个入口，重放属异常，覆盖比报错更容易从库里看出来）。
async fn open_run_in(pool: &sqlx::SqlitePool, o: &OpenRun<'_>, cfg: &AgentRuntimeConfig) -> Result<(), String> {
    let role_row = sqlx::query("SELECT name FROM agent_info WHERE id = ?")
        .bind(o.agent_id)
        .fetch_optional(pool)
        .await
        .unwrap_or(None);
    let agent_name: Option<String> =
        role_row.and_then(|r| r.try_get::<Option<String>, _>("name").ok().flatten());

    // M2：角色定义落版。这一条失败只让「角色钉」退化成无版本号——
    // 建档整批失败的代价是让用户的运行彻底查不到，二者不对等。
    let role_version = match crate::agent::definition::ensure_revision(pool, o.agent_id).await {
        Ok(rev) => Some(rev.label()),
        Err(e) => {
            tracing::warn!(
                "[agent] run: 角色定义落版失败（角色钉无版本号）run_id={}：{e}",
                o.run_id
            );
            None
        }
    };

    sqlx::query(
        "INSERT OR REPLACE INTO agent_run \
         (run_id, agent_id, agent_name, session_id, round_id, workspace, project_id, llm_model, \
          status, started_at, owner_pid, created_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(o.run_id)
    .bind(o.agent_id)
    // clone 而非 move：下面 collect_pins 还要用这个名字给角色快照带上人读标签。
    .bind(agent_name.clone())
    .bind(o.session_id)
    .bind(o.round_id)
    .bind(cfg.workspace.as_deref())
    // v46：本次实际绑定的工程（不是角色的授权清单）。未绑工程写 NULL，不回填猜测值。
    .bind(cfg.project_id.as_deref())
    .bind(if cfg.llm_model_name.is_empty() { None } else { Some(cfg.llm_model_name.as_str()) })
    .bind(status::RUNNING)
    .bind(now_ms())
    .bind(std::process::id() as i64)
    .bind(now_ms())
    .execute(pool)
    .await
    .map_err(|e| format!("agent_run 建档失败：{e}"))?;

    let pins = {
        let mut ps = collect_pins(
            cfg,
            RoleSnapshot { name: agent_name.as_deref(), version: role_version.as_deref() },
        );
        // 知识库在配置里只有 id，名字回查一次补上——快照读不出人等于没快照（真机走查抓出）。
        for p in ps.iter_mut().filter(|p| p.kind == pin_kind::KNOWLEDGE) {
            if p.ref_name.is_none() {
                p.ref_name = sqlx::query_scalar("SELECT name FROM knowledge_base WHERE id = ?")
                    .bind(&p.ref_id)
                    .fetch_optional(pool)
                    .await
                    .unwrap_or(None);
            }
        }
        ps
    };
    for p in &pins {
        sqlx::query(
            "INSERT OR REPLACE INTO agent_run_asset_pin (run_id, kind, ref_id, ref_name, digest) \
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(o.run_id)
        .bind(p.kind)
        .bind(&p.ref_id)
        .bind(p.ref_name.as_deref())
        .bind(p.digest.as_deref())
        .execute(pool)
        .await
        .map_err(|e| format!("agent_run_asset_pin 写入失败：{e}"))?;
    }

    tracing::info!(
        "[agent] run: 建档 run_id={} agent_id={} 快照条数={} workspace={:?}",
        o.run_id,
        o.agent_id,
        pins.len(),
        cfg.workspace,
    );
    Ok(())
}

/// 起播建档（对外）：失败只 warn，不打断运行。
pub async fn open_run(app: &AppHandle, o: &OpenRun<'_>, cfg: &AgentRuntimeConfig) {
    let pool = match crate::agent::engine::round_compactor::get_pool(app).await {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!("[agent] run: 建档跳过（取池失败）run_id={}：{e}", o.run_id);
            return;
        }
    };
    if let Err(e) = open_run_in(&pool, o, cfg).await {
        tracing::warn!("[agent] run: {e}（run_id={}，运行继续）", o.run_id);
    }
}

/// 记下这次运行开头那份工作空间快照的坐标（T3）。
///
/// 快照本体早就在抄了（`ws_snapshot::snapshot_workspace`，`pipeline.rs:289`），
/// 但目录只按 `(agent_id, 时间戳)` 命名——没有这行绑定，就说不清"哪份对应哪次运行"，
/// "一键回退"只能让用户在一排时间戳里猜。
///
/// 失败只 warn 不打断运行：快照已经落盘，写不进台账不影响它能被回退，
/// 影响的是入口找不找得到——所以这里也不能静默吞掉。
pub async fn record_snapshot(app: &AppHandle, run_id: &str, stamp: &str, files: u64, bytes: u64) {
    if run_id.is_empty() || stamp.is_empty() {
        return; // 自由会话没有 run_id（未建档），不猜归属
    }
    let pool = match crate::agent::engine::round_compactor::get_pool(app).await {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!("[agent] run: 快照坐标写入跳过（取池失败）run_id={run_id}：{e}");
            return;
        }
    };
    let r = sqlx::query("UPDATE agent_run SET snapshot_stamp = ?, snapshot_files = ?, snapshot_bytes = ? WHERE run_id = ?")
        .bind(stamp)
        .bind(files as i64)
        .bind(bytes as i64)
        .bind(run_id)
        .execute(&pool)
        .await;
    match r {
        Ok(n) if n.rows_affected() == 0 => {
            tracing::warn!("[agent] run: 快照坐标没写进去（run_id={run_id} 不在台账上）")
        }
        Err(e) => tracing::warn!("[agent] run: 快照坐标写入失败 run_id={run_id}：{e}"),
        _ => tracing::info!("[agent] run: 快照已绑定 run_id={run_id} stamp={stamp} 文件={files} 字节={bytes}"),
    }
}

/// 运行终态判据（`run_agent_task` / `run_task_ex` 两个入口共用，避免同一判据在两处漂移）。
///
/// 优先级自上而下：
///  ① 用户取消——人的意图最大，即使 `run_task` 同时报错也记 `cancelled`；
///  ② 外层非正常退出（panic / 硬超时）——原因码由出口自己带出来，不从错误文本反推；
///  ③ 软预算收尾（看门狗提前置 cancel，`run_task` 仍正常返回 Ok）；
///  ④ 流水线内部已 emit task-error——`run_task` 会把 LLM 报错吞成事件后返回 Ok，
///     只看返回值会把失败记成成功；
///  ⑤ T2 活体检查未通过 → `failed / health_failed`。判据来自工程自己声明的
///     构建/测试命令（`agent_project.health_checks`），结果明细落 `agent_run_health`。
///     排在 `degraded` 之前是有意的：**"项目已经不活了"比"有个步骤被跳过"更不能被读成成功**。
///     两边的信息都留在 error 文本里，不因为先判了健康就把降级记录丢掉。
///  ⑥ 有步骤被跳过或未获授权 → `partial`（M1-3）。跑完 ≠ 干成——台账把"没干成"
///     记成"干成了"是最不能犯的错（M1-2 真机验证时撞见：只读规划档跳步仍记 succeeded）；
///  ⑦ 成功。
#[allow(clippy::too_many_arguments)]
pub fn decide_terminal(
    user_cancelled: bool,
    outer: &Result<(), (&'static str, String)>,
    budget_soft: bool,
    inner_error: Option<String>,
    degraded: &[String],
    health_failed: Option<String>,
) -> (&'static str, &'static str, Option<String>) {
    if user_cancelled {
        return (status::CANCELLED, reason::USER_CANCEL, None);
    }
    if let Err((code, msg)) = outer {
        return (status::FAILED, code, Some(msg.clone()));
    }
    if budget_soft {
        return (
            status::FAILED,
            reason::RUN_BUDGET_EXHAUSTED,
            Some("运行预算耗尽（软收尾），已停止发起新步骤".to_string()),
        );
    }
    if let Some(msg) = inner_error {
        return (status::FAILED, reason::LLM_ERROR, Some(msg));
    }
    if let Some(detail) = health_failed {
        let mut text = detail;
        if !degraded.is_empty() {
            // 两笔账都要留：用户既要知道"项目不活了"，也要知道"哪一步本来就没做成"
            text.push_str(&format!("；另有未完成的步骤：{}", degraded.join("；")));
        }
        return (status::FAILED, reason::HEALTH_FAILED, Some(text));
    }
    if !degraded.is_empty() {
        return (
            status::PARTIAL,
            reason::COMPLETED_WITH_SKIPS,
            Some(degraded.join("；")),
        );
    }
    (status::SUCCEEDED, reason::DONE, None)
}

/// 写终态可测核心：带半终态条件做 CAS（沿用 squad 清扫的教训 F011/#7——
/// SELECT 与 UPDATE 之间若有别的出口已写终态，迟到写不得覆盖）。
/// 已是终态的行返回 Ok(0)，调用方据此知道"这一轮被写过两次"。
async fn finalize_run_in(
    pool: &sqlx::SqlitePool,
    run_id: &str,
    new_status: &str,
    ended_reason: &str,
    error: Option<&str>,
    prompt_tokens: u64,
    completion_tokens: u64,
) -> Result<u64, String> {
    let r = sqlx::query(&format!(
        "UPDATE agent_run \
         SET status = ?, ended_reason = ?, error = ?, finished_at = ?, \
             prompt_tokens = ?, completion_tokens = ? \
         WHERE run_id = ? AND status IN {}",
        semi_terminal_in_clause()
    ))
    .bind(new_status)
    .bind(ended_reason)
    .bind(error)
    .bind(now_ms())
    .bind(prompt_tokens as i64)
    .bind(completion_tokens as i64)
    .bind(run_id)
    .execute(pool)
    .await
    .map_err(|e| format!("agent_run 终态写入失败：{e}"))?;

    tracing::info!(
        "[agent] run: 终态 run_id={} status={} reason={} tokens={}/{} 影响行={}",
        run_id,
        new_status,
        ended_reason,
        prompt_tokens,
        completion_tokens,
        r.rows_affected(),
    );
    Ok(r.rows_affected())
}

/// 写终态（对外）：token 用量从当轮轨迹桶取（终态时桶还在，`emit_task_done` 已回填）。
pub async fn finalize_run(app: &AppHandle, run_id: &str, new_status: &str, ended_reason: &str, error: Option<&str>) {
    let (p, c) = crate::agent::events::run_trace_usage(run_id);
    let Ok(pool) = crate::agent::engine::round_compactor::get_pool(app).await else {
        tracing::warn!("[agent] run: 终态落库跳过（取池失败）run_id={run_id}");
        return;
    };
    if let Err(e) = finalize_run_in(&pool, run_id, new_status, ended_reason, error, p, c).await {
        tracing::warn!("[agent] run: {e}（run_id={run_id}）");
        return;
    }
    // 落库成功才回写内存态：台账是权威词汇，注册表只是它的缓存。
    // 不回填这一步，MCP 的 agent_get_status 就只会报三态粗化副本，
    // 把 partial / completed_with_skips 说成 done（真机 2026-12-03 实测到）。
    let rt = app.state::<crate::agent::engine::runtime::AgentRuntime>();
    let mut reg = rt.run_registry.lock().await;
    if let Some(rec) = reg.get_mut(run_id) {
        rec.ledger_status = Some(new_status.to_string());
        rec.ended_reason = Some(ended_reason.to_string());
    }
}

/// 事件流已归档 → 置 `trace_persisted=1`（运行行可能已终态，故不带状态条件）。
pub async fn mark_trace_persisted(app: &AppHandle, run_id: &str) {
    let Ok(pool) = crate::agent::engine::round_compactor::get_pool(app).await else { return };
    let _ = sqlx::query("UPDATE agent_run SET trace_persisted = 1 WHERE run_id = ?")
        .bind(run_id)
        .execute(&pool)
        .await;
}

/// 启动清扫可测核心：上一进程遗留的半终态运行收敛为 `blocked`。
///
/// 判"无主"的口径与 v41 小分队会话清扫一致：
///  - owner_pid 为空或异 PID → 无主，清扫；
///  - owner_pid 为本进程 → 启动竞态下可能有在跑的 run，绝不触碰。
/// 单条 UPDATE 自带 `status IN (半终态)` 条件，与并发终态写互斥。
async fn sweep_orphan_runs_in(pool: &sqlx::SqlitePool) -> usize {
    let my_pid = std::process::id() as i64;
    let clause = semi_terminal_in_clause();
    let primary = sqlx::query(&format!(
        "UPDATE agent_run \
         SET status = ?, ended_reason = ?, finished_at = ? \
         WHERE status IN {clause} AND (owner_pid IS NULL OR owner_pid <> ?)",
    ))
    .bind(status::BLOCKED)
    .bind(reason::ORPHANED)
    .bind(now_ms())
    .bind(my_pid)
    .execute(pool)
    .await;
    match primary {
        Ok(v) => v.rows_affected() as usize,
        // owner_pid 列缺失（升级后首个启动序列里本清扫可能先于前端建列）→ 退回无列语义。
        // 该窗口内本进程尚无 run 建档，无条件清扫安全。
        Err(_) => sqlx::query(&format!(
            "UPDATE agent_run SET status = ?, ended_reason = ?, finished_at = ? \
             WHERE status IN {clause}",
        ))
        .bind(status::BLOCKED)
        .bind(reason::ORPHANED)
        .bind(now_ms())
        .execute(pool)
        .await
        .map(|v| v.rows_affected() as usize)
        .unwrap_or(0),
    }
}

/// 启动清扫（对外）：把上一进程遗留的 running 收敛为 `blocked`。
/// 这是"中断"这一状态能被看见的唯一途径——否则库里会永远留着一堆假装在跑的行。
pub async fn sweep_orphan_runs(app: &AppHandle) -> usize {
    let Ok(pool) = crate::agent::engine::round_compactor::get_pool(app).await else {
        return 0;
    };
    let n = sweep_orphan_runs_in(&pool).await;
    if n > 0 {
        tracing::info!("[agent] run: 启动清扫将 {n} 条遗留 running 收敛为 blocked");
    }
    n
}

#[cfg(test)]
mod tests {
    /// 状态词汇表与等待方判据必须一致：`decide_terminal` 能产出的每一个终态，
    /// `commands::is_terminal_status` 都得认。漏一个（真机 2026-12-03 就漏过 `failed`）
    /// 的后果不是报错，而是等待方把已终结的运行当"还在跑"，一直空转到超时。
    #[test]
    fn every_terminal_status_is_recognised_by_waiters() {
        use crate::agent::commands::is_terminal_status;
        for s in [
            status::SUCCEEDED,
            status::PARTIAL,
            status::FAILED,
            status::CANCELLED,
            status::BLOCKED,
            // 内存三态兜底（自由会话等没建档的路径）
            "done",
            "error",
        ] {
            assert!(is_terminal_status(s), "{s} 是终态但等待方不认");
        }
        // 非终态不能被误判，否则 wait 会在运行中途就提前返回
        assert!(!is_terminal_status(status::RUNNING));
        assert!(!is_terminal_status(status::AWAITING_DECISION));
        assert!(!is_terminal_status(""));
    }
    use super::*;
    use sqlx::Row;
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    use std::str::FromStr;

    /// 测试库直接吃**真实的 init.sql**（而不是手写最小列）。
    /// 理由：引擎写侧的表名/列名与前端 DDL 一旦漂移，`cargo check` 与 `tsc` 都查不出来
    /// （SQL 是字符串），但真库第一次建档就炸。让测试建同一份表，漂移当场变红。
    const INIT_SQL: &str = include_str!("../../../src/assets/sql/init.sql");

    async fn pool_with_tables() -> sqlx::SqlitePool {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(SqliteConnectOptions::from_str("sqlite::memory:").unwrap())
            .await
            .unwrap();
        let mut failures = Vec::new();
        for stmt in INIT_SQL.split(';') {
            let s = stmt.trim();
            // 纯注释块（分号之间的说明文字）交给 sqlite 只会报"无语句"，跳过即可。
            if s.is_empty() || s.lines().all(|l| l.trim().is_empty() || l.trim_start().starts_with("--")) {
                continue;
            }
            if let Err(e) = sqlx::query(s).execute(&pool).await {
                failures.push(format!("{}｜{}", e, s.chars().take(60).collect::<String>()));
            }
        }
        assert!(failures.is_empty(), "init.sql 有语句在 SQLite 上执行失败：{failures:#?}");
        sqlx::query("INSERT INTO agent_info (id, name, identifier, system_prompt, run_mode, created_at, updated_at) \
             VALUES ('agt-1','测试角色','t-probe','你是测试角色','controlled',1,1)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO knowledge_base (id, identifier, name, created_at, updated_at) \
             VALUES ('kb-1','t-kb','产品资料库',1,1)")
            .execute(&pool)
            .await
            .unwrap();
        pool
    }

    fn cfg(prompt: &str) -> AgentRuntimeConfig {
        AgentRuntimeConfig {
            agent_id: "agt-1".into(),
            system_prompt: prompt.into(),
            llm_model_name: "gpt-test".into(),
            workspace: Some("E:/tmp/ws".into()),
            kb_ids: vec!["kb-1".into()],
            ..Default::default()
        }
    }

    async fn role_digest(pool: &sqlx::SqlitePool, rid: &str) -> String {
        sqlx::query_scalar::<_, String>(
            "SELECT digest FROM agent_run_asset_pin WHERE run_id=? AND kind='role'",
        )
        .bind(rid)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn insert_run_row(pool: &sqlx::SqlitePool, rid: &str, st: &str, pid: Option<i64>) {
        sqlx::query(
            "INSERT INTO agent_run (run_id, agent_id, status, started_at, owner_pid, created_at) \
             VALUES (?, 'agt-1', ?, 1, ?, 1)",
        )
        .bind(rid)
        .bind(st)
        .bind(pid)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn status_of(pool: &sqlx::SqlitePool, rid: &str) -> String {
        sqlx::query_scalar::<_, String>("SELECT status FROM agent_run WHERE run_id=?")
            .bind(rid)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn open_run_inserts_running_row_with_ownership() {
        let pool = pool_with_tables().await;
        let cfgv = cfg("你是测试角色");
        open_run_in(
            &pool,
            &OpenRun { run_id: "r-1", agent_id: "agt-1", session_id: Some("s-1"), round_id: Some("round-1") },
            &cfgv,
        )
        .await
        .unwrap();

        let row = sqlx::query("SELECT status, agent_name, llm_model, owner_pid, session_id FROM agent_run WHERE run_id='r-1'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(row.try_get::<String, _>("status").unwrap(), status::RUNNING);
        assert_eq!(row.try_get::<String, _>("agent_name").unwrap(), "测试角色");
        assert_eq!(row.try_get::<String, _>("llm_model").unwrap(), "gpt-test");
        assert_eq!(row.try_get::<i64, _>("owner_pid").unwrap(), std::process::id() as i64);
        assert_eq!(row.try_get::<Option<String>, _>("session_id").unwrap().unwrap(), "s-1");
    }

    async fn revision_count(pool: &sqlx::SqlitePool, agent_id: &str) -> i64 {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM agent_definition_revision WHERE agent_id=?")
            .bind(agent_id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn definition_of(pool: &sqlx::SqlitePool, agent_id: &str, rev: i64) -> String {
        sqlx::query_scalar::<_, String>(
            "SELECT definition FROM agent_definition_revision WHERE agent_id=? AND revision=?",
        )
        .bind(agent_id)
        .bind(rev)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn role_version_ignores_per_run_assembly_and_tracks_definition() {
        let pool = pool_with_tables().await;
        // 同一份定义，两轮"装配后"的 system_prompt 不同（产物契约 / 能力大纲每轮都往里追加）。
        open_run_in(
            &pool,
            &OpenRun { run_id: "r-a", agent_id: "agt-1", session_id: None, round_id: None },
            &cfg("你是测试角色\n\n### 产物契约\n- A.md"),
        )
        .await
        .unwrap();
        open_run_in(
            &pool,
            &OpenRun { run_id: "r-b", agent_id: "agt-1", session_id: None, round_id: None },
            &cfg("你是测试角色\n\n### 产物契约\n- B.md"),
        )
        .await
        .unwrap();
        let va = role_digest(&pool, "r-a").await;
        let vb = role_digest(&pool, "r-b").await;
        assert_eq!(va, vb, "装配噪声不得进版本判据——否则同一角色每轮都是一个新版本");
        assert_eq!(va, "v1", "角色钉记的是版本号（首版 v1），不再是 16 位摘要");
        assert_eq!(revision_count(&pool, "agt-1").await, 1, "反复运行同一版定义不得累积版本");

        // 定义真的改了 → 版本号必须 +1。
        sqlx::query("UPDATE agent_info SET system_prompt = '你是测试角色（已改）' WHERE id = 'agt-1'")
            .execute(&pool)
            .await
            .unwrap();
        open_run_in(
            &pool,
            &OpenRun { run_id: "r-c", agent_id: "agt-1", session_id: None, round_id: None },
            &cfg("你是测试角色（已改）"),
        )
        .await
        .unwrap();
        let vc = role_digest(&pool, "r-c").await;
        assert_eq!(vc, "v2", "落库正文变了就该出新版本：{vc}");

        // M2 的验收句："上周那次用的哪一版定义"——旧版正文必须还读得回来，且不被新版覆盖。
        let v1 = definition_of(&pool, "agt-1", 1).await;
        assert!(v1.contains("你是测试角色"), "v1 正文应含当时的系统提示原文");
        assert!(!v1.contains("已改"), "v1 必须是改动前那一版，不能被最新定义覆盖");
        // 四格齐备（缺格 = 版本还原不完整，"当时怎么配的"答不全）
        for grid in ["## 身份", "## 任务与产物", "## 门禁", "## 能力引用"] {
            assert!(v1.contains(grid), "聚合文档缺少一格 {grid}：{v1}");
        }
        assert!(v1.contains("受控执行"), "门禁格应带运行模式的人读说法");
    }

    /// 版本判据取的是**设计时的绑定关系**，不是 cfg 里的装配结果（definition.rs 口径 3）。
    /// 反例锚：会话内临时启用一个技能（`@` 提及，不写库）若被算进指纹，
    /// 用户只是临时开关一下就多出一个"角色版本"，归因链当场作废。
    #[tokio::test]
    async fn session_toggle_does_not_bump_version_but_real_mount_does() {
        let pool = pool_with_tables().await;
        open_run_in(
            &pool,
            &OpenRun { run_id: "t-1", agent_id: "agt-1", session_id: None, round_id: None },
            &cfg("你是测试角色"),
        )
        .await
        .unwrap();

        // 本轮 cfg 里多挂了一个技能（模拟 @ 提及临时启用，库里没有这条绑定）。
        let mut toggled = cfg("你是测试角色");
        toggled.skill_tools.push(crate::agent::plugins::skill_adapter::SkillToolWrapper {
            skill_id: "sk-temp".into(),
            skill_name: "临时启用的技能".into(),
            skill_description: "仅本轮生效".into(),
            skill_markdown: "# 正文".into(),
            skill_path: String::new(),
        });
        open_run_in(
            &pool,
            &OpenRun { run_id: "t-2", agent_id: "agt-1", session_id: None, round_id: None },
            &toggled,
        )
        .await
        .unwrap();
        assert_eq!(role_digest(&pool, "t-2").await, "v1", "会话内临时启停不得产生新版本");

        // 真绑定（写进 agent_skill_ref）→ 定义变了，该出新版。
        sqlx::query("INSERT INTO skill_info (id, identifier, name, instruction, created_at, updated_at) \
             VALUES ('sk-1','t-skill','正式技能','x',1,1)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO agent_skill_ref (id, agent_id, skill_id, is_active, created_at, updated_at) VALUES ('asr-1','agt-1','sk-1',1,1,1)")
            .execute(&pool)
            .await
            .unwrap();
        open_run_in(
            &pool,
            &OpenRun { run_id: "t-3", agent_id: "agt-1", session_id: None, round_id: None },
            &cfg("你是测试角色"),
        )
        .await
        .unwrap();
        assert_eq!(role_digest(&pool, "t-3").await, "v2", "能力引用（绑定关系）变更就是定义变更");
        assert!(definition_of(&pool, "agt-1", 2).await.contains("正式技能"), "能力引用格要列出挂了什么");
    }

    #[tokio::test]
    async fn pins_carry_readable_names_not_only_uuids() {
        let pool = pool_with_tables().await;
        open_run_in(
            &pool,
            &OpenRun { run_id: "r-name", agent_id: "agt-1", session_id: None, round_id: None },
            &cfg("p"),
        )
        .await
        .unwrap();
        let named = sqlx::query(
            "SELECT kind, ref_name FROM agent_run_asset_pin WHERE run_id='r-name' ORDER BY kind",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        let got: Vec<(String, Option<String>)> = named
            .iter()
            .map(|r| (r.try_get::<String, _>("kind").unwrap(), r.try_get::<Option<String>, _>("ref_name").unwrap()))
            .collect();
        assert!(
            got.contains(&("role".into(), Some("测试角色".into()))),
            "角色快照要带名字，不能只有一串 UUID：{got:?}"
        );
        assert!(
            got.contains(&("knowledge".into(), Some("产品资料库".into()))),
            "知识库在配置里只有 id，建档时必须回查名字：{got:?}"
        );
    }

    #[tokio::test]
    async fn terminal_write_is_cas_guarded() {
        let pool = pool_with_tables().await;
        let cfgv = cfg("x");
        open_run_in(
            &pool,
            &OpenRun { run_id: "r-2", agent_id: "agt-1", session_id: None, round_id: None },
            &cfgv,
        )
        .await
        .unwrap();

        let first = finalize_run_in(&pool, "r-2", status::SUCCEEDED, reason::DONE, None, 120, 45).await.unwrap();
        assert_eq!(first, 1);
        // 取消出口后到（真实场景：软超时看门狗与 run_task 返回竞争）——不能把 succeeded 改成 cancelled。
        let second = finalize_run_in(&pool, "r-2", status::CANCELLED, reason::USER_CANCEL, None, 0, 0).await.unwrap();
        assert_eq!(second, 0, "终态一经落定不可被迟到写改写");

        let row = sqlx::query("SELECT status, ended_reason, prompt_tokens, finished_at FROM agent_run WHERE run_id='r-2'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(row.try_get::<String, _>("status").unwrap(), status::SUCCEEDED);
        assert_eq!(row.try_get::<String, _>("ended_reason").unwrap(), reason::DONE);
        assert_eq!(row.try_get::<i64, _>("prompt_tokens").unwrap(), 120);
        assert!(row.try_get::<Option<i64>, _>("finished_at").unwrap().is_some());
    }

    #[tokio::test]
    async fn decide_terminal_priority_order() {
        // ① 用户取消：即使同时有 panic，也记 cancelled（人的意图最大）。
        let outer_panic: Result<(), (&'static str, String)> =
            Err((reason::PANIC, "运行内部异常退出（panic）".into()));
        assert_eq!(
            decide_terminal(true, &outer_panic, false, Some("x".into()), &[], None).0,
            status::CANCELLED
        );
        // ② 外层非正常退出优先于软预算与内部错误。
        let d = decide_terminal(false, &outer_panic, true, Some("y".into()), &[], None);
        assert_eq!((d.0.as_ref(), d.1.as_ref()), (status::FAILED, reason::PANIC));
        // ④ run_task 返回 Ok 但流水线内部已 emit task-error ⇒ 不能记成功。
        let d = decide_terminal(false, &Ok(()), false, Some("LLM 429".into()), &[], None);
        assert_eq!((d.0.as_ref(), d.1.as_ref()), (status::FAILED, reason::LLM_ERROR));
        assert_eq!(d.2.as_deref(), Some("LLM 429"));
        // ③ 软预算收尾。
        assert_eq!(
            decide_terminal(false, &Ok(()), true, None, &[], None).1,
            reason::RUN_BUDGET_EXHAUSTED
        );
        // ⑥ 有步骤被跳过 ⇒ partial，并把原因带在 error 列（M1-3 新增，跑完 ≠ 干成）。
        let d = decide_terminal(
            false,
            &Ok(()),
            false,
            None,
            &["native__write_file 未获授权，本步骤已跳过".to_string(), "步骤 2「部署」失败后被跳过".to_string()],
            None,
        );
        assert_eq!((d.0.as_ref(), d.1.as_ref()), (status::PARTIAL, reason::COMPLETED_WITH_SKIPS));
        let note = d.2.clone().unwrap();
        assert!(note.contains("native__write_file") && note.contains("部署"), "{note}");
        // ⑦ 全绿。
        let d = decide_terminal(false, &Ok(()), false, None, &[], None);
        assert_eq!((d.0.as_ref(), d.1.as_ref()), (status::SUCCEEDED, reason::DONE));
    }

    /// **T2 判据（要给得出不同答案）**：同一次"步骤全跑完"的运行，
    /// 活体检查通过 ⇒ `succeeded/done`；不通过 ⇒ `failed/health_failed`，且明细进 error。
    /// 若有人把健康检查的结论降级成"只写日志不改终态"，这两行断言会同时挂掉。
    #[test]
    fn health_check_outcome_changes_the_verdict() {
        let healthy = decide_terminal(false, &Ok(()), false, None, &[], None);
        let broken = decide_terminal(
            false,
            &Ok(()),
            false,
            None,
            &[],
            Some("活体检查 1/2 条未通过：「test」单测未通过 src/a.py:42".to_string()),
        );
        assert_eq!((healthy.0, healthy.1), (status::SUCCEEDED, reason::DONE));
        assert_eq!((broken.0, broken.1), (status::FAILED, reason::HEALTH_FAILED));
        assert_ne!(broken.0, healthy.0, "项目不活与全绿必须给出不同终态");
        let err = broken.2.as_deref().unwrap_or_default();
        assert!(err.contains("src/a.py:42"), "明细要能直接读出是哪个文件哪一行：{err}");

        // 两笔账都要留：同时有"步骤被跳过"时，终态取更严重的那条，降级信息并进 error
        let both = decide_terminal(
            false,
            &Ok(()),
            false,
            None,
            &["步骤 3「部署」失败后被跳过".to_string()],
            Some("活体检查 1/1 条未通过".to_string()),
        );
        assert_eq!((both.0, both.1), (status::FAILED, reason::HEALTH_FAILED));
        let err = both.2.as_deref().unwrap_or_default();
        assert!(err.contains("活体检查") && err.contains("步骤 3"), "两笔都得留下：{err}");
    }


    /// M1-A「终态由工具提交」的回归判据（交接件要求：必须能给出**不同答案**）。
    ///
    /// 两次调用唯一的差别是那个「未提交终态」的降级原因在不在——即模型有没有调用
    /// `native__submit_step_result`。终态必须因此不同：自报完成（文本收口）而未提交，
    /// 台账不许记 `succeeded`。若有人把这条判据改回"跑完就算成功"，本测试的两行
    /// assert_eq 会同时挂掉。
    #[test]
    fn submitted_step_and_unsubmitted_step_get_different_verdicts() {
        let note = format!(
            "步骤 1「生成报表」{}",
            crate::agent::engine::pipeline::UNSUBMITTED_NOTE
        );
        let submitted = decide_terminal(false, &Ok(()), false, None, &[], None);
        let unsubmitted = decide_terminal(false, &Ok(()), false, None, &[note], None);
        assert_eq!((submitted.0, submitted.1), (status::SUCCEEDED, reason::DONE));
        assert_eq!(
            (unsubmitted.0, unsubmitted.1),
            (status::PARTIAL, reason::COMPLETED_WITH_SKIPS)
        );
        assert_ne!(submitted.0, unsubmitted.0, "提交与未提交必须给出不同终态，否则 M1-A 等于没做");
        let reason_text = unsubmitted.2.as_deref().unwrap_or_default();
        assert!(reason_text.contains("native__submit_step_result"), "{reason_text}");
    }

    #[tokio::test]
    async fn sweep_only_converges_orphaned_rows() {
        let pool = pool_with_tables().await;
        let my = std::process::id() as i64;
        insert_run_row(&pool, "live", status::RUNNING, Some(my)).await; // 本进程在跑
        insert_run_row(&pool, "dead", status::RUNNING, Some(my + 9999)).await; // 上一进程遗留
        insert_run_row(&pool, "nopid", status::RUNNING, None).await; // 列缺失期写入
        insert_run_row(&pool, "done", status::SUCCEEDED, Some(my + 9999)).await; // 已终态
        insert_run_row(&pool, "wait", status::AWAITING_DECISION, Some(my + 9999)).await;

        let n = sweep_orphan_runs_in(&pool).await;
        assert_eq!(n, 3, "无主 running ×2 + 卡决策 ×1 = 3");

        assert_eq!(status_of(&pool, "live").await, status::RUNNING, "本进程在跑的 run 绝不被清扫");
        assert_eq!(status_of(&pool, "dead").await, status::BLOCKED);
        assert_eq!(status_of(&pool, "nopid").await, status::BLOCKED);
        assert_eq!(status_of(&pool, "wait").await, status::BLOCKED);
        assert_eq!(status_of(&pool, "done").await, status::SUCCEEDED, "已终态不重写");
    }
}
