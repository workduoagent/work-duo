//! 运行实体（AgentStudio 升级 M0 · 支柱一「运行身份」）。
//!
//! 一次运行从此是一个有身份、有状态机、可回看的对象，而不是散在内存桶里等终态才落盘的日志。
//! 表结构见 `src/assets/sql/init.sql` 的 `agent_run` / `agent_run_asset_pin`（schema v42）。
//!
//! 修掉的根因（方案 §2 #2/#3/#4，T5-a 补 #P1）：
//!  - 旧实现只有 `agent_run_trace`，且由 `emit_task_done` 在**终态**才写盘——卡在审批、
//!    崩溃、被强杀的运行库里一行都没有，"昨天那次卡在哪一步"物理上无法回答；
//!  - 前端 `RunDagCanvas` / `DecisionCenter` 已在演"一次运行"，但 `runtimeStore` 里没有
//!    runId，面板状态全在内存，切走即丢；
//!  - P1（T5-a）：`status::AWAITING_DECISION` 曾**只有声明、全仓没有产生方**——"在等人点头"
//!    与"正在干活"在库里长得一样，进程被杀后两者又一起收敛成 `blocked/orphaned`。
//!    产生方现在是本模块的 `awaiting_decision`（四个挂起入口把等待包在它里面），
//!    收割器按死前所处状态分成 `blocked/orphaned_awaiting`（等决策时被杀）与
//!    `blocked/orphaned`（干活中被杀）两个终态。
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
    /// 等待用户点头（半终态，**活的**：既不算完成也不算中断）。
    /// T5-a 起有产生方：`run::park_wait` 在四个挂起入口（审批 / 计划确认 / 步骤恢复 /
    /// 方案选择）置位，收到决策或超时后由 `unpark` 复原为 `running`。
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
    /// 进程没了、但它**当时正在等人工决策**（对应 status::BLOCKED）。
    /// 与 `ORPHANED` 分开的理由就是 T5-a 的判别性判据：`ORPHANED` 是"干活干到一半没的"，
    /// 这条是"卡在等人点头时没的"——续跑点完全不同（前者重跑那一步，后者先把那张卡重新显示）。
    /// 状态词不新增（`blocked` 仍是唯一的中断态），细分只落在这张原因码表上。
    pub const ORPHANED_AWAITING: &str = "orphaned_awaiting";
    /// T2 活体检查未通过（工程构建不了 / 测试不绿），对应 `status::FAILED`。
    /// 与 `COMPLETED_WITH_SKIPS` 分开的理由：那条是"跑完了但有步骤打折"，
    /// 这条是"跑完了，可项目已经不活了"——后者不能说"这次交付能用"。
    pub const HEALTH_FAILED: &str = "health_failed";
    /// B01·F-T6-04/05：零交付（plan 里有写类步骤，但本次没有任何业务文件改动），
    /// 对应 `status::FAILED`。"跑完了"不等于"干成了"：只读了一圈、写了个记忆区文档，
    /// 都不是交付。与 `HEALTH_FAILED` 分开的理由：那条是"改出来的东西把项目改坏了"，
    /// 这条是"压根没有可验的东西"。与 `COMPLETED_WITH_SKIPS` 分开的理由：那条是
    /// "有步骤打折但整体有交付"，这条是整体交付为零。
    pub const NO_EFFECTIVE_CHANGE: &str = "no_effective_change";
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
    /// 断点续跑：这一次是接着哪一次跑的（v51 新列，普通运行为 None）。
    /// 续跑算**新一次运行**（方案附录 E.4 #1 已采纳）——两次中断并到一行会把 token、
    /// 耗时、改动台账、快照全部串台，运行记录页就答不出"这次比上次多干了什么"。
    pub resumed_from: Option<&'a str>,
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
          status, started_at, owner_pid, created_at, resumed_from) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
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
    // v51（T5-c）：续跑来源。普通运行写 NULL 而不是空串——"没有来源"与"来源是空"
    // 是两回事，后者会让 `WHERE resumed_from = ?` 把没续跑过的行也算进结果。
    .bind(o.resumed_from)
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
///  ⑥ 零交付（B01·F-T6-04/05）→ `failed / no_effective_change`。写类步骤存在而本次
///     没有任何业务文件改动——"跑完了"不等于"干成了"，不得落 `completed_with_skips`
///     假绿。排在 health_failed 之后：项目被改坏了（health_failed）比"没改任何东西"
///     信息量更大；排在 degraded 之前：零交付比"有步骤打折"更根本。
///  ⑦ 有步骤被跳过或未获授权 → `partial`（M1-3）。跑完 ≠ 干成——台账把"没干成"
///     记成"干成了"是最不能犯的错（M1-2 真机验证时撞见：只读规划档跳步仍记 succeeded）；
///  ⑧ 成功。
#[allow(clippy::too_many_arguments)]
pub fn decide_terminal(
    user_cancelled: bool,
    outer: &Result<(), (&'static str, String)>,
    budget_soft: bool,
    inner_error: Option<String>,
    degraded: &[String],
    health_failed: Option<String>,
    zero_change: Option<String>,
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
        if let Some(zc) = zero_change {
            // B01：健康结论压过零交付定终态，但零交付那笔账不能被吃掉
            text.push_str(&format!("；{zc}"));
        }
        return (status::FAILED, reason::HEALTH_FAILED, Some(text));
    }
    if let Some(detail) = zero_change {
        let mut text = detail;
        if !degraded.is_empty() {
            text.push_str(&format!("；另有未完成的步骤：{}", degraded.join("；")));
        }
        return (status::FAILED, reason::NO_EFFECTIVE_CHANGE, Some(text));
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

/// 等待决策期间"在等什么"的记账文案（只进日志，不进库）。
///
/// 🔴 `kind` 取值必须与 `commands::probe_run_pending` 返回的 `kind` 同一张词表
/// （`tool` / `plan` / `recovery` / `choice`）：那是 MCP 侧对外报挂起现场用的词汇，
/// 台账这边另起一套名字，就是本仓已经修过一次的那种状态词汇分裂（`fb9a91c`）。
#[derive(Debug, Clone)]
pub struct AwaitingInfo {
    pub kind: &'static str,
    pub detail: String,
}

impl AwaitingInfo {
    pub fn new(kind: &'static str, detail: impl Into<String>) -> Self {
        Self { kind, detail: detail.into() }
    }
}

/// 挂起等待人工决策期间的台账守卫（T5-a · 修 P1「park 状态从不落库」）。
///
/// 旧实现：`status::AWAITING_DECISION` 声明了却**全仓没有产生方**，于是"在等人点头"
/// 与"正在干活"在库里长得一样，进程被杀后两者又一起收敛成 `blocked/orphaned`
/// ——续跑无从区分该从哪儿接（方案附录 E.1 P1）。
///
/// 为什么是 RAII 而不是「调用点自己 park + 对称 unpark」：挂起后有 4 条离开路径
/// （决策 / 超时 / 取消 / 整条 Future 被 drop）。手写配对最容易漏的是最后一条——
/// 取消与拒绝分支直接 `return`，漏掉的后果恰好是 P1 换个地方复发（台账一直停在
/// `awaiting_decision`）。故显式出口调 `unpark().await`（顺序有保证），
/// 守卫的 Drop 只兜"没走到显式出口"那条路径（异步补写，顺序不保证但状态是 CAS 的）。
///
/// 写失败只 warn 不打断运行（与 `open_run`/`finalize_run` 同一口径）：观测面不能让正事干不成。
pub struct WaitGuard<'a> {
    app: &'a AppHandle,
    run_id: String,
    /// 仍然生效的等待原因；`unpark()` 取走它。
    pending: Option<AwaitingInfo>,
}

impl Drop for WaitGuard<'_> {
    fn drop(&mut self) {
        if self.pending.take().is_none() {
            return; // 已显式 unpark，正常收口
        }
        let rid = self.run_id.clone();
        if rid.is_empty() {
            return;
        }
        // 提前退出路径（取消/拒绝的 `return`、panic、整条 Future 被 drop）：把台账复原补上。
        // 拿不到运行时（不在 tokio 上下文）就不补——那条行会由启动清扫收敛成
        // `blocked/orphaned_awaiting`，仍然比谎报"没在等人"诚实。
        if tokio::runtime::Handle::try_current().is_err() {
            tracing::warn!("[agent] run: 守卫补位 unpark 无 tokio 运行时（run_id={rid}）");
            return;
        }
        let app = self.app.clone();
        tokio::spawn(async move {
            unpark(&app, &rid).await;
        });
    }
}

/// 包住一次「等人工决策」的挂起：进前置 `awaiting_decision`，出后置回 `running`。
///
/// **这是本仓唯一合法的挂起入口。** 四类卡（工具审批 / 计划确认 / 步骤恢复 / 方案选择）
/// 全部经它——挂起可见性只有一处实现，新增第五类卡只要走这条链就自动带上，
/// 绕过它则由 §3 门禁第⑧项（广播卡片却不经挂起入口）当场报红。
///
/// 为什么传 Future 而不是传闭包：调用点写成 `awaiting_decision(app, info, hub.wait(flag)).await`，
/// 括号里就是原本那行等待，改动面最小；且 unpark 与 wait 在同一函数体内，结构上无法漏配。
pub async fn awaiting_decision<F>(app: &AppHandle, info: AwaitingInfo, wait: F) -> F::Output
where
    F: std::future::Future,
{
    let mut guard = park_wait(app, info).await;
    let out = wait.await;
    guard.unpark().await;
    out
}

/// 进入"等待人工决策"：置位台账 + 内存注册表，返回守卫（drop 时兜底复原）。
/// 只由 `awaiting_decision` 调用，别处不要直接用（那会造出第二个挂起入口）。
/// `info` 是这次挂起在等的是什么，随守卫一起登记，供 `unpark` 时写日志——
/// 查"这次到底等了谁"用得上。
///
/// 自由会话等没有建档的 run_id（空串）直接返回空守卫，调用方无需判空。
async fn park_wait<'a>(app: &'a AppHandle, info: AwaitingInfo) -> WaitGuard<'a> {
    let run_id = crate::agent::events::current_run_id();
    let mut pending = None;
    if !run_id.is_empty() {
        match park(app, &run_id, &info).await {
            Ok(true) => pending = Some(info),
            Ok(false) => {
                // 行不存在（未建档/已回收）或已不在 running（已终态、或已在等待中）。
                // 后者是真信号：一个 run 嵌套挂起会把外层挂起态盖掉，本函数不做计数栈。
                tracing::debug!("[agent] run: park 未置位（无台账行或状态已变）run_id={run_id}");
            }
            Err(e) => tracing::warn!("[agent] run: {e}（run_id={run_id}，运行继续）"),
        }
    }
    WaitGuard { app, run_id, pending }
}

/// 结束等待：`guard.unpark().await`。重复调用幂等（第二次直接返回）。
impl WaitGuard<'_> {
    pub async fn unpark(&mut self) {
        let Some(info) = self.pending.take() else { return };
        if self.run_id.is_empty() {
            return;
        }
        unpark(&self.app, &self.run_id).await;
        tracing::info!(
            "[agent] run: 等待结束 run_id={} 等的是={} 详情={}",
            self.run_id,
            info.kind,
            info.detail
        );
    }
}

/// 把台账状态回写内存注册表（`run_registry` 是台账的缓存，MCP `agent_get_status` 读它）。
/// 不回填这一步，运行中挂起/恢复在 `agent_get_status` 里就永远显示 `running`，
/// 外部驱动只能靠超时猜"它是不是在等我"（真机 2026-12-03 实测到同类偏差：
/// 台账是 partial、工具报 done）。
async fn sync_registry(app: &AppHandle, run_id: &str, ledger_status: &str, ended_reason: Option<&str>) {
    let rt = app.state::<crate::agent::engine::runtime::AgentRuntime>();
    let mut reg = rt.run_registry.lock().await;
    if let Some(rec) = reg.get_mut(run_id) {
        rec.ledger_status = Some(ledger_status.to_string());
        if let Some(r) = ended_reason {
            rec.ended_reason = Some(r.to_string());
        }
    }
}

/// 置位（守卫与单测共用）：只在 `status = running` 的行上生效，**不写 `finished_at`**
/// （写了就成了终态）。返回是否真的置上。
async fn park(app: &AppHandle, run_id: &str, info: &AwaitingInfo) -> Result<bool, String> {
    let pool = crate::agent::engine::round_compactor::get_pool(app)
        .await
        .map_err(|e| format!("park 跳过（取池失败）：{e}"))?;
    let parked = park_in(&pool, run_id).await?;
    if parked {
        sync_registry(app, run_id, status::AWAITING_DECISION, None).await;
        // 台账翻了就广播：运行记录页只活刷新"起播/终态"三个事件，不补这一条的话
        // "在等人点头"仍要手动刷新才看得见——那 T5-a 只修了一半。
        crate::agent::events::emit_run_status(
            app,
            &crate::agent::events::RunStatusPayload {
                run_id,
                status: status::AWAITING_DECISION,
                awaiting: Some(info.kind),
                detail: Some(info.detail.as_str()),
            },
        );
        tracing::info!(
            "[agent] run: 进入等待决策 run_id={} 类型={} 详情={}",
            run_id,
            info.kind,
            info.detail,
        );
    }
    Ok(parked)
}

/// 复原（守卫与单测共用）：只把"正在等待决策"的行放回 `running`，**不碰其他状态**。
/// 因此迟到/重复的 unpark 都不会把已终结的运行复活。
async fn unpark(app: &AppHandle, run_id: &str) {
    let Ok(pool) = crate::agent::engine::round_compactor::get_pool(app).await else {
        tracing::warn!("[agent] run: unpark 跳过（取池失败）run_id={run_id}");
        return;
    };
    match unpark_in(&pool, run_id).await {
        Ok(true) => {
            sync_registry(app, run_id, status::RUNNING, None).await;
            crate::agent::events::emit_run_status(
                app,
                &crate::agent::events::RunStatusPayload {
                    run_id,
                    status: status::RUNNING,
                    awaiting: None,
                    detail: None,
                },
            );
        }
        Ok(false) => {
            // 两种可能：运行已终态（正常），或它压根没被 park 成功过（异常，值得看一眼）。
            tracing::debug!("[agent] run: unpark 未命中（已终态或未置位）run_id={run_id}");
        }
        Err(e) => tracing::warn!("[agent] run: {e}（run_id={run_id}）"),
    }
}

async fn park_in(pool: &sqlx::SqlitePool, run_id: &str) -> Result<bool, String> {
    let r = sqlx::query("UPDATE agent_run SET status = ? WHERE run_id = ? AND status = ?")
        .bind(status::AWAITING_DECISION)
        .bind(run_id)
        .bind(status::RUNNING)
        .execute(pool)
        .await
        .map_err(|e| format!("agent_run park 写入失败：{e}"))?;
    Ok(r.rows_affected() > 0)
}

async fn unpark_in(pool: &sqlx::SqlitePool, run_id: &str) -> Result<bool, String> {
    let r = sqlx::query("UPDATE agent_run SET status = ? WHERE run_id = ? AND status = ?")
        .bind(status::RUNNING)
        .bind(run_id)
        .bind(status::AWAITING_DECISION)
        .execute(pool)
        .await
        .map_err(|e| format!("agent_run unpark 写入失败：{e}"))?;
    Ok(r.rows_affected() > 0)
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
    sync_registry(app, run_id, new_status, Some(ended_reason)).await;
}

/// 事件流已归档 → 置 `trace_persisted=1`（运行行可能已终态，故不带状态条件）。
pub async fn mark_trace_persisted(app: &AppHandle, run_id: &str) {
    let Ok(pool) = crate::agent::engine::round_compactor::get_pool(app).await else { return };
    let _ = sqlx::query("UPDATE agent_run SET trace_persisted = 1 WHERE run_id = ?")
        .bind(run_id)
        .execute(&pool)
        .await;
}

/// 半终态 → `blocked` 的单条收敛（启动清扫的两条 UPDATE 共用）。
/// `by_owner=false` 是 `owner_pid` 列缺失时的退路（升级后首个启动序列里本清扫可能先于
/// 前端建列；该窗口内本进程尚无 run 建档，无条件清扫安全）。
/// 返回 `None` = 语句失败（列缺失或库不可用），调用方据此决定是否走退路。
async fn sweep_half_terminal(
    pool: &sqlx::SqlitePool,
    from_status: &str,
    ended_reason: &str,
    by_owner: bool,
) -> Option<usize> {
    let sql = if by_owner {
        "UPDATE agent_run SET status = ?, ended_reason = ?, finished_at = ? \
         WHERE status = ? AND (owner_pid IS NULL OR owner_pid <> ?)"
    } else {
        "UPDATE agent_run SET status = ?, ended_reason = ?, finished_at = ? WHERE status = ?"
    };
    let mut q = sqlx::query(sql)
        .bind(status::BLOCKED)
        .bind(ended_reason)
        .bind(now_ms())
        .bind(from_status);
    if by_owner {
        q = q.bind(std::process::id() as i64);
    }
    q.execute(pool).await.map(|v| v.rows_affected() as usize).ok()
}

/// 启动清扫可测核心：上一进程遗留的半终态运行收敛为 `blocked`。
///
/// 判"无主"的口径与 v41 小分队会话清扫一致：
///  - owner_pid 为空或异 PID → 无主，清扫；
///  - owner_pid 为本进程 → 启动竞态下可能有在跑的 run，绝不触碰。
/// 每条 UPDATE 自带 `status = ?` 条件，与并发终态写互斥。
///
/// **T5-a 起是两条 UPDATE，而不是一条 `status IN (…)` + CASE**（修 P1 的下半边）：
/// 死前"正在等人工点头"（`awaiting_decision`）与"正在干活"（`running`）必须落成两个不同的
/// 终态——`blocked/orphaned_awaiting` 与 `blocked/orphaned`。绑回同一个值就是这条判据没过，
/// 而续跑点根本不同（前者要先把那张卡重新显示，后者要重跑那一步）。
/// 次序有意义：先收敛等待态，第二条的 `status = running` 条件才碰不到已改写的行。
async fn sweep_orphan_runs_in(pool: &sqlx::SqlitePool) -> usize {
    let awaiting = match sweep_half_terminal(pool, status::AWAITING_DECISION, reason::ORPHANED_AWAITING, true).await {
        Some(n) => n,
        None => sweep_half_terminal(pool, status::AWAITING_DECISION, reason::ORPHANED_AWAITING, false)
            .await
            .unwrap_or(0),
    };
    let running = match sweep_half_terminal(pool, status::RUNNING, reason::ORPHANED, true).await {
        Some(n) => n,
        None => sweep_half_terminal(pool, status::RUNNING, reason::ORPHANED, false).await.unwrap_or(0),
    };
    if awaiting > 0 {
        tracing::info!("[agent] run: 启动清扫将 {awaiting} 条「等人工决策时被杀」的遗留收敛为 blocked/orphaned_awaiting");
    }
    awaiting + running
}

/// 启动清扫（对外）：把上一进程遗留的半终态运行收敛为 `blocked`。
/// 这是"中断"这一状态能被看见的唯一途径——否则库里会永远留着一堆假装在跑的行。
pub async fn sweep_orphan_runs(app: &AppHandle) -> usize {
    let Ok(pool) = crate::agent::engine::round_compactor::get_pool(app).await else {
        return 0;
    };
    let n = sweep_orphan_runs_in(&pool).await;
    if n > 0 {
        tracing::info!("[agent] run: 启动清扫共收敛 {n} 条遗留半终态运行（等决策 / 干活中被杀按 ended_reason 细分）");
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

    async fn ended_reason_of(pool: &sqlx::SqlitePool, rid: &str) -> Option<String> {
        sqlx::query_scalar::<_, Option<String>>("SELECT ended_reason FROM agent_run WHERE run_id=?")
            .bind(rid)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn finished_at_of(pool: &sqlx::SqlitePool, rid: &str) -> Option<i64> {
        sqlx::query_scalar::<_, Option<i64>>("SELECT finished_at FROM agent_run WHERE run_id=?")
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
            &OpenRun { run_id: "r-1", agent_id: "agt-1", session_id: Some("s-1"), round_id: Some("round-1") , resumed_from: None },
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
            &OpenRun { run_id: "r-a", agent_id: "agt-1", session_id: None, round_id: None , resumed_from: None },
            &cfg("你是测试角色\n\n### 产物契约\n- A.md"),
        )
        .await
        .unwrap();
        open_run_in(
            &pool,
            &OpenRun { run_id: "r-b", agent_id: "agt-1", session_id: None, round_id: None , resumed_from: None },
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
            &OpenRun { run_id: "r-c", agent_id: "agt-1", session_id: None, round_id: None , resumed_from: None },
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
            &OpenRun { run_id: "t-1", agent_id: "agt-1", session_id: None, round_id: None , resumed_from: None },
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
            &OpenRun { run_id: "t-2", agent_id: "agt-1", session_id: None, round_id: None , resumed_from: None },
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
            &OpenRun { run_id: "t-3", agent_id: "agt-1", session_id: None, round_id: None , resumed_from: None },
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
            &OpenRun { run_id: "r-name", agent_id: "agt-1", session_id: None, round_id: None , resumed_from: None },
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
            &OpenRun { run_id: "r-2", agent_id: "agt-1", session_id: None, round_id: None , resumed_from: None },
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
            decide_terminal(true, &outer_panic, false, Some("x".into()), &[], None, None).0,
            status::CANCELLED
        );
        // ② 外层非正常退出优先于软预算与内部错误。
        let d = decide_terminal(false, &outer_panic, true, Some("y".into()), &[], None, None);
        assert_eq!((d.0.as_ref(), d.1.as_ref()), (status::FAILED, reason::PANIC));
        // ④ run_task 返回 Ok 但流水线内部已 emit task-error ⇒ 不能记成功。
        let d = decide_terminal(false, &Ok(()), false, Some("LLM 429".into()), &[], None, None);
        assert_eq!((d.0.as_ref(), d.1.as_ref()), (status::FAILED, reason::LLM_ERROR));
        assert_eq!(d.2.as_deref(), Some("LLM 429"));
        // ③ 软预算收尾。
        assert_eq!(
            decide_terminal(false, &Ok(()), true, None, &[], None, None).1,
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
            None,
        );
        assert_eq!((d.0.as_ref(), d.1.as_ref()), (status::PARTIAL, reason::COMPLETED_WITH_SKIPS));
        let note = d.2.clone().unwrap();
        assert!(note.contains("native__write_file") && note.contains("部署"), "{note}");
        // ⑦ 全绿。
        let d = decide_terminal(false, &Ok(()), false, None, &[], None, None);
        assert_eq!((d.0.as_ref(), d.1.as_ref()), (status::SUCCEEDED, reason::DONE));
        // ⑥' B01·F-T6-04/05：零交付 ⇒ failed/no_effective_change，不得落 completed_with_skips
        // 假绿；同时有降级记录时两笔账都留在 error 里（与 health_failed 同一处理）。
        let zero = decide_terminal(false, &Ok(()), false, None, &[], None, Some("本次运行含 3 个写类步骤，但没有改动任何业务文件——本次交付为零".to_string()));
        assert_eq!(
            (zero.0.as_ref(), zero.1.as_ref()),
            (status::FAILED, reason::NO_EFFECTIVE_CHANGE),
            "零交付必须给专门原因码（判别性：与 partial/completed_with_skips 必须不同）"
        );
        let zero_and_degraded = decide_terminal(
            false,
            &Ok(()),
            false,
            None,
            &["步骤 2「实现」预算耗尽收尾（暂定完成）".to_string()],
            None,
            Some("本次运行含 3 个写类步骤，但没有改动任何业务文件——本次交付为零".to_string()),
        );
        assert_eq!(
            (zero_and_degraded.0.as_ref(), zero_and_degraded.1.as_ref()),
            (status::FAILED, reason::NO_EFFECTIVE_CHANGE),
            "零交付压过降级（C2-1 现场不得再落 completed_with_skips）"
        );
        let zerr = zero_and_degraded.2.as_deref().unwrap_or_default();
        assert!(zerr.contains("交付为零") && zerr.contains("步骤 2"), "两笔账都要留：{zerr}");
        // 判别性：全绿 + 零交付记录不存在（detect 判 None）⇒ 仍是 succeeded。
        let ok = decide_terminal(false, &Ok(()), false, None, &[], None, None);
        assert_eq!((ok.0.as_ref(), ok.1.as_ref()), (status::SUCCEEDED, reason::DONE));
    }

    /// **T2 判据（要给得出不同答案）**：同一次"步骤全跑完"的运行，
    /// 活体检查通过 ⇒ `succeeded/done`；不通过 ⇒ `failed/health_failed`，且明细进 error。
    /// 若有人把健康检查的结论降级成"只写日志不改终态"，这两行断言会同时挂掉。
    #[test]
    fn health_check_outcome_changes_the_verdict() {
        let healthy = decide_terminal(false, &Ok(()), false, None, &[], None, None);
        let broken = decide_terminal(
            false,
            &Ok(()),
            false,
            None,
            &[],
            Some("活体检查 1/2 条未通过：「test」单测未通过 src/a.py:42".to_string()),
            None,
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
            None,
        );
        assert_eq!((both.0, both.1), (status::FAILED, reason::HEALTH_FAILED));
        let err = both.2.as_deref().unwrap_or_default();
        assert!(err.contains("活体检查") && err.contains("步骤 3"), "两笔都得留下：{err}");

        // B01：health_failed 压过 zero_change（"改坏了"比"没改东西"信息量更大），
        // 零交付结论并进 error 不丢。
        let health_and_zero = decide_terminal(
            false,
            &Ok(()),
            false,
            None,
            &[],
            Some("活体检查 1/1 条未通过".to_string()),
            Some("本次运行含 1 个写类步骤，但没有改动任何业务文件——本次交付为零".to_string()),
        );
        assert_eq!(
            (health_and_zero.0.as_ref(), health_and_zero.1.as_ref()),
            (status::FAILED, reason::HEALTH_FAILED),
            "health_failed 优先于 zero_change"
        );
        assert!(
            health_and_zero.2.as_deref().unwrap_or_default().contains("交付为零"),
            "零交付结论不能被健康结论吃掉"
        );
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
        let submitted = decide_terminal(false, &Ok(()), false, None, &[], None, None);
        let unsubmitted = decide_terminal(false, &Ok(()), false, None, &[note], None, None);
        assert_eq!((submitted.0, submitted.1), (status::SUCCEEDED, reason::DONE));
        assert_eq!(
            (unsubmitted.0, unsubmitted.1),
            (status::PARTIAL, reason::COMPLETED_WITH_SKIPS)
        );
        assert_ne!(submitted.0, unsubmitted.0, "提交与未提交必须给出不同终态，否则 M1-A 等于没做");
        let reason_text = unsubmitted.2.as_deref().unwrap_or_default();
        assert!(reason_text.contains("native__submit_step_result"), "{reason_text}");
    }

    /// T5-a 机检（防 P1 复发）：**任何向人广播"待决卡片"的代码，都必须经 `awaiting_decision` 挂起台账**。
    ///
    /// 为什么需要这条而不是只靠上面那几个行为测试：P1 的本质不是"某个状态没落库"，
    /// 而是"**弹卡**与**台账可见**是两处代码，加一类卡就会漏一处"。行为测试只能证明
    /// 已经接上的那四处没掉，挡不住第五处不接。这条扫描的是全部落点：
    /// 只要某个 .rs 里出现了五张卡之一的广播调用，同一个文件就必须出现挂起入口。
    /// 新写一类卡（比如"要不要覆盖这份文件"）忘了 park，这里当场红。
    #[test]
    fn every_decision_card_broadcast_parks_the_ledger() {
        const CARDS: [&str; 5] = [
            "emit_awaiting_approval(",
            "emit_member_awaiting_approval(",
            "emit_plan_approval_needed(",
            "emit_recovery_needed(",
            "emit_choice_needed(",
        ];
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/src/agent");
        let mut files: Vec<std::path::PathBuf> = Vec::new();
        collect_rs(std::path::Path::new(root), &mut files);
        assert!(files.len() > 20, "扫不到 agent/ 源码目录（CARGO_MANIFEST_DIR={root}）");
        let mut offenders: Vec<String> = Vec::new();
        let mut card_files: Vec<String> = Vec::new();
        for f in &files {
            // events.rs 是这五个函数的定义处，不参与"调用方必须 park"的判定。
            if f.file_name().map(|n| n == "events.rs").unwrap_or(false) {
                continue;
            }
            let Ok(src) = std::fs::read_to_string(f) else { continue };
            let Some(at) = CARDS.iter().find_map(|c| src.find(c).map(|i| (*c, i))) else {
                continue;
            };
            let name = f.file_name().and_then(|n| n.to_str()).unwrap_or("?").to_string();
            card_files.push(format!("{name}:{}", at.0));
            if !src.contains("awaiting_decision(") {
                offenders.push(format!("{name} 广播卡片 {} 却没经挂起入口", at.0));
            }
        }
        assert!(
            card_files.len() >= 4,
            "只扫到 {} 个弹卡文件（应为 tool_round / runtime / pipeline / native 四处）：{card_files:?}",
            card_files.len()
        );
        assert!(
            offenders.is_empty(),
            "P1 复发：这些文件会弹卡但不会把台账置成 awaiting_decision：{offenders:#?}"
        );
    }

    /// T5-a 机检：**挂起态的写权限只有本模块有**。
    /// 状态词汇表唯一事实源是 `run.rs`（`fb9a91c` 的教训），别处再写一次 SQL 字面量
    /// 就是第二份真相——下一次改名或加档必然漏改它。
    #[test]
    fn only_this_module_writes_the_parked_status() {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/src/agent");
        let mut files: Vec<std::path::PathBuf> = Vec::new();
        collect_rs(std::path::Path::new(root), &mut files);
        let mut offenders: Vec<String> = Vec::new();
        for f in &files {
            if f.file_name().map(|n| n == "run.rs").unwrap_or(false) {
                continue;
            }
            let Ok(src) = std::fs::read_to_string(f) else { continue };
            if src.contains("'awaiting_decision'") || src.contains("\"awaiting_decision\"") {
                offenders.push(
                    f.file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("?")
                        .to_string(),
                );
            }
        }
        assert!(
            offenders.is_empty(),
            "这些文件里出现了挂起态的裸字面量，状态词汇表不再是唯一源：{offenders:#?}"
        );
        // 反向确认产生方还在（删掉它 = P1 以另一种形式回来：声明了但没人产生）。
        let here = include_str!("run.rs");
        assert!(
            here.contains("bind(status::AWAITING_DECISION)"),
            "AWAITING_DECISION 必须仍有产生方（park 写路径）"
        );
        assert!(
            here.contains("pub async fn awaiting_decision"),
            "挂起入口必须仍然对外（四个 hub 的等待都包在它上面）"
        );
    }

    fn collect_rs(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                collect_rs(&p, out);
            } else if p.extension().map(|x| x == "rs").unwrap_or(false) {
                out.push(p);
            }
        }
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

    /// T5-a 的判别性判据（§2.1）在库层的固化版本：**两个终态必须不相等**。
    /// 弹审批卡不点直接杀进程（`wait` 行）与不弹卡中途杀进程（`dead` 行），
    /// 收敛后的 (status, ended_reason) 必须不同——相同就说明"在等人点头"和"被杀"
    /// 又塌回一个值，续跑无从决定该重跑那一步还是先把那张卡重新显示出来。
    #[tokio::test]
    async fn killed_while_parked_and_killed_mid_step_converge_differently() {
        let pool = pool_with_tables().await;
        let my = std::process::id() as i64;
        insert_run_row(&pool, "mid_step", status::RUNNING, Some(my + 9999)).await;
        insert_run_row(&pool, "parked", status::AWAITING_DECISION, Some(my + 9999)).await;

        assert_eq!(sweep_orphan_runs_in(&pool).await, 2);

        let mid = (status_of(&pool, "mid_step").await, ended_reason_of(&pool, "mid_step").await);
        let parked = (status_of(&pool, "parked").await, ended_reason_of(&pool, "parked").await);
        assert_eq!(mid.0, status::BLOCKED);
        assert_eq!(mid.1.as_deref(), Some(reason::ORPHANED));
        assert_eq!(parked.0, status::BLOCKED);
        assert_eq!(parked.1.as_deref(), Some(reason::ORPHANED_AWAITING));
        assert_ne!(mid, parked, "等决策时被杀与干活时被杀收敛成同一个终态 ⇒ P1 复发");
    }

    /// park 只改状态，不许留任何终态副作用。
    /// `finished_at` 一旦写上，这一行就同时是"在等待"和"已结束"——读侧（运行记录页的耗时列、
    /// 成本归因、续跑取"最后一次活动时刻"）都会拿到一个看起来自洽但假的值。
    #[tokio::test]
    async fn park_marks_awaiting_without_terminal_side_effects() {
        let pool = pool_with_tables().await;
        let my = std::process::id() as i64;
        insert_run_row(&pool, "p1", status::RUNNING, Some(my)).await;

        assert!(park_in(&pool, "p1").await.unwrap(), "running 行必须能被置位");
        assert_eq!(status_of(&pool, "p1").await, status::AWAITING_DECISION);
        assert_eq!(finished_at_of(&pool, "p1").await, None, "park 不许写 finished_at");
        assert_eq!(ended_reason_of(&pool, "p1").await, None, "park 不是终态，不该带原因码");
        // 重复 park 幂等（嵌套挂起时第二条不得声称自己置了位——它没改变任何事实）
        assert!(!park_in(&pool, "p1").await.unwrap(), "已等待的行重复 park 不应命中");
        // 已终结的行 park 不动它
        insert_run_row(&pool, "p2", status::SUCCEEDED, Some(my)).await;
        assert!(!park_in(&pool, "p2").await.unwrap(), "终态行不得被挂起态盖掉");
    }

    #[tokio::test]
    async fn unpark_only_restores_parked_rows() {
        let pool = pool_with_tables().await;
        let my = std::process::id() as i64;
        insert_run_row(&pool, "u1", status::RUNNING, Some(my)).await;
        park_in(&pool, "u1").await.unwrap();
        assert!(unpark_in(&pool, "u1").await.unwrap());
        assert_eq!(status_of(&pool, "u1").await, status::RUNNING);
        assert_eq!(finished_at_of(&pool, "u1").await, None, "unpark 同样不该留下终态痕迹");
        // 迟到/重复的 unpark 不得把已终结的运行复活——这是"等待中被用户停止"的真实形态。
        assert!(!unpark_in(&pool, "u1").await.unwrap(), "running 行不该被 unpark 改写");
        finalize_run_in(&pool, "u1", status::CANCELLED, reason::USER_CANCEL, None, 0, 0)
            .await
            .unwrap();
        assert!(!unpark_in(&pool, "u1").await.unwrap(), "已取消的行不得被 unpark 复活成 running");
        assert_eq!(status_of(&pool, "u1").await, status::CANCELLED);
    }

    /// 挂起态不能把运行 stranded：等待期间用户点停止、或整轮跑完，终态写必须照常命中。
    /// 判据在 `semi_terminal_in_clause()` 里——它含 `awaiting_decision`，
    /// 一旦有人把它收窄成只剩 running，等待中的运行就永远写不上终态。
    #[tokio::test]
    async fn parked_run_can_still_be_finalized() {
        let pool = pool_with_tables().await;
        let my = std::process::id() as i64;
        insert_run_row(&pool, "f1", status::RUNNING, Some(my)).await;
        park_in(&pool, "f1").await.unwrap();
        assert_eq!(
            finalize_run_in(&pool, "f1", status::CANCELLED, reason::USER_CANCEL, None, 3, 4)
                .await
                .unwrap(),
            1,
            "等待中的运行必须能被终态覆盖（半终态清单含 awaiting_decision）"
        );
        assert_eq!(status_of(&pool, "f1").await, status::CANCELLED);
        assert!(finished_at_of(&pool, "f1").await.is_some(), "终态才写 finished_at");
    }

    /// 挂起 → 收到决策 → 进程再被杀：这一行必须回到 `running`，
    /// 于是下一次启动收敛出来的还是 `orphaned`，而不是"等决策时被杀"。
    /// 少了这条，unpark 写漏就等于把"干活中被杀"谎报成"等人中被杀"——判据反过来也成立。
    #[tokio::test]
    async fn unparked_run_sweeps_as_mid_step_not_parked() {
        let pool = pool_with_tables().await;
        let other = std::process::id() as i64 + 9999;
        insert_run_row(&pool, "r1", status::RUNNING, Some(other)).await;
        park_in(&pool, "r1").await.unwrap();
        unpark_in(&pool, "r1").await.unwrap();
        sweep_orphan_runs_in(&pool).await;
        assert_eq!(
            ended_reason_of(&pool, "r1").await.as_deref(),
            Some(reason::ORPHANED),
            "决策已收到却被杀 ⇒ 该记干活中断，不该冒领 orphaned_awaiting"
        );
    }
}
/* ============================ T7-4 重放器（golden-event replay） ============================ */

/// T7-4 重放验收的一条结果。
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplayVerdict {
    pub run_id: String,
    /// 台账真实终态（权威）。
    pub ledger_status: String,
    pub ledger_reason: String,
    /// 重放算出的终态（从归档事件 + 缝外台账两表重建 decide_terminal 的 7 参）。
    pub replay_status: String,
    pub replay_reason: String,
    /// 重放错误文本与台账 error 是否一致（partial 的降级清单逐字段比对）。
    pub error_match: bool,
    /// 重放用的 7 参（取证面：缝的形状 visible）。
    pub inputs: ReplayInputs,
    /// 逐字段一致 = true。任一不一致即为“缝切错”，调用方停下报告。
    pub verdict_match: bool,
    /// 不一致字段明细（空 = 全一致）。
    pub mismatches: Vec<String>,
}

/// `decide_terminal` 的 7 参快照（取证：哪些参数从哪个来源重建）。
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplayInputs {
    /// ① user_cancelled：归档无直接事件，从台账 reason=user_cancel 反查（终态已定的运行才重放）。
    pub user_cancelled: bool,
    /// ② outer：run_task 返回 Err 的场景（panic）——台账 reason=panic 反查。
    pub outer_code: Option<String>,
    /// ③ budget_soft：软收尾，从台账 reason 反查。
    pub budget_soft: bool,
    /// ④ inner_error：归档 agent-task-error 事件 payload.message（首条）。
    pub inner_error: Option<String>,
    /// ⑤ degraded：从归档事件流重建（tool_finished 拒绝文案 / status 自动跳过文案）。
    pub degraded: Vec<String>,
    /// ⑥ health_failed：缝外台账 `agent_run_health`（有未过行即组装摘要）。
    pub health_failed: Option<String>,
    /// ⑦ zero_change：缝外台账 `agent_run_change`（无业务文件行 + 归档计划存在）。
    pub zero_change: Option<String>,
}

/// 重放一条历史运行的**终态判定**（T7-4 判据：门禁结论与台账终态逐字段一致）。
///
/// 只重建 `decide_terminal` 的输入并复跑判定函数本身——**不重放工具执行**（工具副作用
/// 不可重放，文件系统现场也不在）。判据落点：台账终态是“缝外”的权威，重放结果必须与它
/// 逐字段一致；不一致说明判定输入有哪个被记在了“缝内”（序列化边界会丢的地方），
/// 缝切错了要停下报告，不许把不一致抹平成一致。
///
/// 零 LLM 调用、零 token：只读两表 + 复跑纯函数。
pub async fn replay_terminal_from_archive(
    app: &AppHandle,
    run_id: &str,
) -> Result<ReplayVerdict, String> {
    let pool = crate::agent::engine::round_compactor::get_pool(app)
        .await
        .map_err(|e| format!("取池失败：{e}"))?;

    // 台账真实终态（权威侧）
    let ledger = sqlx::query(
        "SELECT status, ended_reason, coalesce(error,'') AS error FROM agent_run WHERE run_id = ?",
    )
    .bind(run_id)
    .fetch_optional(&pool)
    .await
    .map_err(|e| format!("台账查询失败：{e}"))?
    .ok_or_else(|| format!("run 不存在：{run_id}"))?;
    let ledger_status: String = ledger.try_get("status").map_err(|e| e.to_string())?;
    let ledger_reason: String = ledger.try_get("ended_reason").map_err(|e| e.to_string())?;
    let ledger_error: String = ledger.try_get("error").map_err(|e| e.to_string())?;

    // 归档事件流
    let trace = sqlx::query("SELECT events_json FROM agent_run_trace WHERE run_id = ?")
        .bind(run_id)
        .fetch_optional(&pool)
        .await
        .map_err(|e| format!("轨迹查询失败：{e}"))?;
    let events_json: String = match trace {
        Some(t) => t.try_get("events_json").map_err(|e| e.to_string())?,
        None => {
            return Err(format!(
                "该运行没有归档轨迹（trace_persisted=0 或已被淘汰）：{run_id}"
            ))
        }
    };
    let events: Vec<serde_json::Value> =
        serde_json::from_str(&events_json).map_err(|e| format!("事件流解析失败：{e}"))?;

    // ── 从归档事件重建可还原的参数 ──
    let mut inner_error: Option<String> = None;
    let mut degraded: Vec<String> = Vec::new();
    let mut saw_budget_error = false;
    let mut saw_user_cancel_error = false;
    for e in &events {
        let p = e.get("payload").cloned().unwrap_or(serde_json::Value::Null);
        let ptype = p.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let etype = e.get("event").and_then(|v| v.as_str()).unwrap_or("");
        // ④ inner_error：task-error 的 message（与 emit_task_error 写桶的语义一致，只取首条）
        if ptype == "agent-task-error" || etype == "agent-task-error" {
            if inner_error.is_none() {
                if let Some(m) = p.get("message").and_then(|v| v.as_str()) {
                    inner_error = Some(m.to_string());
                }
            }
            // ③① 反查信号：error 文案是预算耗尽/用户取消的唯一携带方
            if let Some(m) = p.get("message").and_then(|v| v.as_str()) {
                if m.contains("预算耗尽") {
                    saw_budget_error = true;
                }
                if m.contains("取消") {
                    saw_user_cancel_error = true;
                }
            }
        }
        // ⑤ degraded ①：审批拒绝/跳过 → tool_finished 的“未获授权”文案（record_unexecuted_tool 落）
        if ptype == "tool_finished" {
            if let Some(step) = p.get("step") {
                let result = step.get("result").and_then(|v| v.as_str()).unwrap_or("");
                let tool = step.get("toolName").and_then(|v| v.as_str()).unwrap_or("");
                if result.contains("未授权") && !tool.is_empty() {
                    let reason = format!("{tool} 未获授权，本步骤已跳过");
                    if !degraded.contains(&reason) {
                        degraded.push(reason);
                    }
                }
            }
        }
        // ⑤ degraded ②：自动重试未闭环（status 事件“自动跳过”文案）
        if ptype == "status" {
            if let Some(m) = p.get("message").and_then(|v| v.as_str()) {
                if m.contains("自动重试未闭环，自动跳过") {
                    let reason = m.trim().to_string();
                    if !degraded.contains(&reason) {
                        degraded.push(reason);
                    }
                }
            }
        }
        // ⑤ degraded ③：超轮熔断收尾的步骤（step_finished 的 evidence 带“超轮收尾”）
        // ⇒ 模型没经 submit_step_result 提交 ⇒ run_pipeline 记 UNSUBMITTED_NOTE 降级。
        // 台账文案形状（pipeline.rs:526）：步骤 {step}「{title}」未提交步骤终态（…）。
        if ptype == "step_finished" {
            let plan = p.get("plan").cloned().unwrap_or(serde_json::Value::Null);
            let evidence = plan.get("evidence").and_then(|v| v.as_str()).unwrap_or("");
            if evidence.contains("超轮收尾") {
                let step_no = plan.get("step").and_then(|v| v.as_i64()).unwrap_or(0);
                let full = plan.get("title").and_then(|v| v.as_str()).unwrap_or("");
                // plan.title 形如「步骤 2/5：实现订单渠道与 rec 兼容」——取标题段
                let title = full
                    .split('：')
                    .nth(1)
                    .unwrap_or(full)
                    .trim()
                    .to_string();
                let reason = format!(
                    "步骤 {step_no}「{title}」未提交步骤终态（native__submit_step_result），本步按产物客观校验打折收口"
                );
                if !degraded.contains(&reason) {
                    degraded.push(reason);
                }
            }
        }
    }

    // ── 缝外台账两表：health_failed / zero_change ──
    // ⑥ health：agent_run_health 任一行 passed=0 ⇒ 组装与 runtime.rs 写入时同形状的摘要
    let health_rows = sqlx::query(
        "SELECT kind, passed, summary FROM agent_run_health WHERE run_id = ? ORDER BY rowid",
    )
    .bind(run_id)
    .fetch_all(&pool)
    .await
    .map_err(|e| format!("health 表查询失败：{e}"))?;
    let health_failed: Option<String> = {
        let failed: Vec<_> = health_rows
            .iter()
            .filter(|r| r.try_get::<i64, _>("passed").unwrap_or(1) == 0)
            .collect();
        if failed.is_empty() {
            None
        } else {
            let total = health_rows.len();
            let mut text = format!("活体检查 {}/{} 条未通过：", total - failed.len(), total);
            for (i, r) in failed.iter().enumerate() {
                let kind: String = r.try_get("kind").unwrap_or_default();
                let summary: String = r.try_get("summary").unwrap_or_default();
                if i > 0 {
                    text.push_str("；");
                }
                text.push_str(&format!("「{kind}」{summary}"));
            }
            Some(text)
        }
    };

    // ⑦ zero_change：B01 同形判据——plan 存在（归档有 plan_generated）且 change 表无业务文件行
    let change_rows = sqlx::query("SELECT path FROM agent_run_change WHERE run_id = ?")
        .bind(run_id)
        .fetch_all(&pool)
        .await
        .map_err(|e| format!("change 表查询失败：{e}"))?;
    let biz_changes: Vec<String> = change_rows
        .iter()
        .filter_map(|r| r.try_get::<String, _>("path").ok())
        .filter(|p| !p.replace('\\', "/").contains(".wd_mem/"))
        .collect();
    let has_plan = events.iter().any(|e| {
        let p = e.get("payload").cloned().unwrap_or(serde_json::Value::Null);
        p.get("type").and_then(|v| v.as_str()) == Some("plan_generated")
    });
    let zero_change: Option<String> = if biz_changes.is_empty() && has_plan {
        Some(
            "本次运行含写类步骤，但没有改动任何业务文件（引擎内部记忆区文件不算交付）——本次交付为零"
                .to_string(),
        )
    } else {
        None
    };

    let inputs = ReplayInputs {
        user_cancelled: ledger_reason == reason::USER_CANCEL || saw_user_cancel_error,
        outer_code: if ledger_reason == reason::PANIC {
            Some(reason::PANIC.to_string())
        } else {
            None
        },
        budget_soft: saw_budget_error && ledger_reason == reason::RUN_BUDGET_EXHAUSTED,
        inner_error: if ledger_reason == reason::LLM_ERROR {
            inner_error
        } else {
            None
        },
        degraded,
        health_failed,
        zero_change,
    };

    // ── 复跑判定函数（门禁判定在缝外，重放复用同一实现）──
    let outer_res: Result<(), (&'static str, String)> = match &inputs.outer_code {
        Some(code) => Err((reason::PANIC, format!("panic：{code}"))),
        None => Ok(()),
    };
    let (replay_status, replay_reason, replay_err) = decide_terminal(
        inputs.user_cancelled,
        &outer_res,
        inputs.budget_soft,
        inputs.inner_error.clone(),
        &inputs.degraded,
        inputs.health_failed.clone(),
        inputs.zero_change.clone(),
    );

    // ── 逐字段比对 ──
    let mut mismatches = Vec::new();
    if replay_status != ledger_status {
        mismatches.push(format!(
            "status 不一致：重放 {replay_status} != 台账 {ledger_status}"
        ));
    }
    if replay_reason != ledger_reason {
        mismatches.push(format!(
            "ended_reason 不一致：重放 {replay_reason} != 台账 {ledger_reason}"
        ));
    }
    // error 文本不要求逐字节（台账文本带重试细节），但重放推导的降级条目
    // 必须全部出现在台账 error 里（partial 降级清单逐条命中）。
    let error_match = match (&replay_err, ledger_error.is_empty()) {
        (None, true) => true,
        (Some(_), true) | (None, false) => false,
        (Some(_), false) => inputs
            .degraded
            .iter()
            .all(|d| ledger_error.contains(d.as_str())),
    };
    if !error_match {
        mismatches.push(
            "error 降级清单不一致：重放推导的条目未全部出现在台账 error".to_string(),
        );
    }

    Ok(ReplayVerdict {
        run_id: run_id.to_string(),
        ledger_status,
        ledger_reason,
        replay_status: replay_status.to_string(),
        replay_reason: replay_reason.to_string(),
        error_match,
        inputs,
        verdict_match: mismatches.is_empty(),
        mismatches,
    })
}
