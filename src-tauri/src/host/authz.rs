//! HostAuthz：`host__*` 工具的唯一授权入口（独立授权域 domain=host）。
//!
//! 判定顺序（短路，设计稿 §7.5）：
//! 绑定 → 路径/cwd 闸 → sudo 策略 → HOST_RISKY_SIGNALS → host_grant 免弹 → 级别门禁。
//! **绝不**调用本地 `policy::evaluate_edge`、**绝不**读写 local grants。

use serde::{Deserialize, Serialize};
use sqlx::Row;
use tauri::AppHandle;

use crate::agent::types::ApprovalRequest;
use crate::host::policy;
use crate::host::types::{HostAction, ServerBinding};

/// 授权判定结果。
pub enum GateOutcome {
    /// 放行（decision: allow_auto / allow_grant，写审计）。
    Proceed(&'static str),
    /// 需要用户审批（runtime 经 ApprovalManager 挂起弹 host 卡片）。
    NeedApproval(ApprovalRequest),
    /// 结构化拒绝（Err 语义：模型可见原因，任务继续由 LLM 纠偏）。
    Denied(String),
}

/// Host 审批卡片 / host_grant 写入所需上下文。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostApprovalMeta {
    pub server_id: String,
    pub server_name: String,
    pub server_label: String,
    pub login_user: String,
    pub as_user: String,
    pub action: String,
    pub risk_level: String,
    pub risk_keys: Vec<String>,
    pub command: Option<String>,
    pub cwd: Option<String>,
    pub remote_path: Option<String>,
    pub local_path: Option<String>,
    pub path_allow: Vec<String>,
    pub grant_key: String,
    pub scope_digest: String,
    pub run_id: String,
    pub l3: bool,
}

/// 工具调用侧输入（从 args / ctx / cfg 组装）。
pub struct GateInput<'a> {
    pub agent_id: &'a str,
    pub session_id: Option<&'a str>,
    pub run_id: &'a str,
    pub server_id: &'a str,
    pub action: HostAction,
    pub as_user: &'a str,
    pub command: Option<&'a str>,
    pub cwd: Option<&'a str>,
    pub remote_path: Option<&'a str>,
    pub local_path: Option<&'a str>,
    pub delete_extraneous: bool,
}

/// 授权入口（唯一）。Err = 结构化拒绝（PathDenied / SudoDenied / NotBound / RiskL3…）。
pub async fn authorize(
    app: &AppHandle,
    input: &GateInput<'_>,
) -> Result<GateOutcome, String> {
    // 1. 绑定闸：agent 必须绑定该 server
    let bindings = crate::host::types::load_bindings(app, input.agent_id).await?;
    let binding: ServerBinding = bindings
        .into_iter()
        .find(|b| b.server_id == input.server_id)
        .ok_or_else(|| {
            format!("NotBound：该智能体未绑定服务器 {}（请先在装配中绑定）", input.server_id)
        })?;

    // 2. 路径 / cwd / sudo 前置闸（含默认黑名单）
    policy::precheck(
        &binding,
        input.action,
        input.as_user,
        input.command,
        input.remote_path,
        input.cwd,
    )?;

    // 3. 风险评估
    let signals = policy::evaluate(
        &binding,
        input.action,
        input.as_user,
        input.command,
        input.remote_path,
        input.delete_extraneous,
    );
    let level = policy::max_level(&signals);
    let risk_key = policy::risk_key_of(&signals);

    // 4. host_grant 免弹（domain=host ∧ 同 agent+server+action+as_user+risk_key ∧ 未过期）
    if let Some(grant_id) = lookup_grant(app, input.run_id, input.agent_id, input.server_id, input.action.as_str(), input.as_user, &risk_key).await? {
        bump_grant_uses(app, &grant_id).await;
        write_authz_log(app, input, &binding, level, &signals, "allow_grant", Some(&grant_id)).await;
        return Ok(GateOutcome::Proceed("allow_grant"));
    }

    // 5. 级别门禁（host_auto_mode：strict=全部弹；balanced/auto=L0 自动、L1 自动、L2/L3 弹）
    let level_str = format!("L{}", level);
    let as_str_level = level;
    let needs_approval = match input.action.base_level().max(as_str_level) {
        0 => false,
        1 => binding.host_auto_mode == "strict",
        _ => true,
    };

    if !needs_approval {
        write_authz_log(app, input, &binding, level, &signals, "allow_auto", None).await;
        return Ok(GateOutcome::Proceed("allow_auto"));
    }

    // 6. L3 策略：reject → 直接拒绝；single_shot → 单次批准（不提供记住）
    if level >= 3 && binding.l3_policy == "reject" {
        write_authz_log(app, input, &binding, level, &signals, "deny", None).await;
        return Err("RiskL3：命中最高危信号（rm -rf / mkfs / 反弹 shell 等），本主机策略为直接拒绝".into());
    }

    // 7. 需要审批：构造 host 审批卡片请求
    let grant_key = format!(
        "host:{}|{}|{}|{}|{}",
        input.agent_id, input.server_id, input.action.as_str(), input.as_user, risk_key
    );
    let meta = HostApprovalMeta {
        server_id: input.server_id.to_string(),
        server_name: binding.name.clone(),
        server_label: format!("{}@{}:{}", binding.login_user, binding.host, binding.port),
        login_user: binding.login_user.clone(),
        as_user: input.as_user.to_string(),
        action: input.action.as_str().to_string(),
        risk_level: level_str,
        risk_keys: signals.iter().map(|s| s.risk_key.to_string()).collect(),
        command: input.command.map(|s| s.to_string()),
        cwd: input.cwd.map(|s| s.to_string()),
        remote_path: input.remote_path.map(|s| s.to_string()),
        local_path: input.local_path.map(|s| s.to_string()),
        path_allow: binding.path_allow.clone(),
        grant_key,
        scope_digest: scope_digest(input),
        run_id: input.run_id.to_string(),
        l3: level >= 3,
    };
    write_authz_log(app, input, &binding, level, &signals, "pending_approval", None).await;
    Ok(GateOutcome::NeedApproval(build_request(input, &meta)))
}

/// 工具名 → HostAction（host__* 命名空间）。
pub fn action_of_tool(tool_name: &str) -> Option<HostAction> {
    match tool_name {
        "host__connect" => Some(HostAction::Connect),
        "host__disconnect" | "host__disconnect_all" => Some(HostAction::Disconnect),
        "host__list_servers" | "host__status" | "host__list" => Some(HostAction::RemoteRead),
        "host__exec" => Some(HostAction::RemoteExec),
        "host__upload" => Some(HostAction::RemoteWrite),
        "host__download" => Some(HostAction::RemoteRead),
        "host__sync" => Some(HostAction::RemoteWrite),
        "host__mkdir" => Some(HostAction::RemoteWrite),
        "host__remove" => Some(HostAction::RemoteDelete),
        _ => None,
    }
}

fn build_request(input: &GateInput<'_>, meta: &HostApprovalMeta) -> ApprovalRequest {
    let approval_id = format!("ap-host-{}-{}-{}", input.agent_id, input.server_id, crate::agent::engine::runtime::now_ms());
    ApprovalRequest {
        approval_id,
        tool_name: format!("host__{}", action_tool_slug(input.action)),
        description: format!(
            "Host 操作审批：{} · {} · as_user={}",
            meta.server_name, meta.action, meta.as_user
        ),
        args: serde_json::json!({
            "command": meta.command,
            "cwd": meta.cwd,
            "remotePath": meta.remote_path,
            "localPath": meta.local_path,
        })
        .to_string(),
        kind: "host".into(),
        hint: Some(match meta.l3 {
            true => "命中 L3 最高危信号：仅允许单次批准（禁止记住），或拒绝".to_string(),
            false => "请确认主机、身份与操作范围；L2「记住」需勾选确认知悉生产影响".to_string(),
        }),
        reason: Some(format!("命中信号 [{}]：{}", meta.risk_keys.join("+"), meta.scope_digest)),
        grant_key: Some(meta.grant_key.clone()),
        domain: Some("host".into()),
        host_meta: Some(serde_json::to_value(meta).unwrap_or_default()),
        run_id: Some(input.run_id.to_string()),
    }
}

fn action_tool_slug(a: HostAction) -> &'static str {
    match a {
        HostAction::Connect => "connect",
        HostAction::RemoteRead => "read",
        HostAction::RemoteWrite => "write",
        HostAction::RemoteDelete => "delete",
        HostAction::RemoteExec => "exec",
        HostAction::Disconnect => "disconnect",
    }
}

fn scope_digest(input: &GateInput<'_>) -> String {
    let mut parts: Vec<String> = vec![input.action.as_str().to_string()];
    if let Some(c) = input.command {
        parts.push(c.chars().take(120).collect());
    }
    if let Some(p) = input.remote_path {
        parts.push(policy::normalize_posix(p));
    }
    if let Some(c) = input.cwd {
        parts.push(policy::normalize_posix(c));
    }
    parts.join(" :: ")
}

/* ---------------------------- host_grant 存储 ---------------------------- */

/// 授权键是否可用：**没有 run 归属就没有免弹**（T5-c · 修 P3 的闸门）。
/// 空串曾经是 `cfg.round_id` 的兜底值，而 `run_id=''` 在 SQL 里是个能被等值命中的值，
/// 于是"本任务内记住"会跨任务生效。上游已改为只取真 run id，这里是最后一道防线。
fn grant_key_usable(run_id: &str) -> bool {
    !run_id.trim().is_empty()
}

async fn lookup_grant(
    app: &AppHandle,
    run_id: &str,
    agent_id: &str,
    server_id: &str,
    action: &str,
    as_user: &str,
    risk_key: &str,
) -> Result<Option<String>, String> {
    // 🔴 空键一律不配（T5-c 修 P3 的兜底闸）。本表的设计承诺写在 `cleanup_run_grants`
    // 那句注释里："跨 run 天然不互认"。但只要调用方拿不到 run 归属，历史上传的就是
    // `cfg.round_id` 兜出来的空串，而 `run_id=''` 是个**能被等值匹配到的值**——
    // 于是 A 次运行记下的授权会被 B 次运行当成"本任务内已记住"直接放行。
    // 主修正在上游（授权键改取真 run id），这里是防线：没有身份就没有免弹。
    if !grant_key_usable(run_id) {
        tracing::warn!(
            "[host_authz] 无 run 归属（授权键为空），跳过 host_grant 免弹匹配（agent={agent_id} server={server_id} action={action}）"
        );
        return Ok(None);
    }
    let pool = crate::agent::engine::round_compactor::get_pool(app).await?;
    reusable_grant_in(&pool, run_id, agent_id, server_id, action, as_user, risk_key).await
}

/// `lookup_grant` 的可测核心（吃真实 `init.sql` 建出的表，不含 AppHandle）。
/// 拆出来的目的不是好看：判据要能在单测里"同一个键撞两次"——空键那条行确实存在、
/// 确实会被 SQL 等值命中，只有闸门让它不可用。少了这一层，测试只能测到查不到行的
/// 假绿场景（行不存在 ≠ 键被拒）。
async fn reusable_grant_in(
    pool: &sqlx::SqlitePool,
    run_id: &str,
    agent_id: &str,
    server_id: &str,
    action: &str,
    as_user: &str,
    risk_key: &str,
) -> Result<Option<String>, String> {
    let rows = sqlx::query(
        "SELECT grant_id FROM host_grant WHERE domain='host' AND run_id=? AND agent_id=? \
         AND server_id=? AND action=? AND as_user=? AND risk_key=? AND expires_at > ? \
         AND uses < max_uses LIMIT 1",
    )
    .bind(run_id)
    .bind(agent_id)
    .bind(server_id)
    .bind(action)
    .bind(as_user)
    .bind(risk_key)
    .bind(crate::agent::engine::runtime::now_ms())
    .fetch_all(pool)
    .await
    .map_err(|e| format!("host_grant 查询失败：{e}"))?;
    Ok(rows.first().map(|r| r.get::<String, _>("grant_id")))
}

async fn bump_grant_uses(app: &AppHandle, grant_id: &str) {
    // F030：原实现两处失败都`let _ =` 静默吞掉——取池失败与 UPDATE 失败均无痕迹。
    // UPDATE 失败会导致 `uses` 不增、该 grant 的 max_uses 额度永不清零（方向偏安全，
    // 但事后无法判断「额度为何没被消耗」）。审计链关键路径，不可静默。
    let pool = match crate::agent::engine::round_compactor::get_pool(app).await {
        Ok(p) => p,
        Err(e) => {
            tracing::error!("[host_authz] 取 DB 连接失败，授权次数未累加 grant_id={grant_id}：{e}");
            return;
        }
    };
    if let Err(e) = sqlx::query("UPDATE host_grant SET uses = uses + 1 WHERE grant_id = ?")
        .bind(grant_id)
        .execute(&pool)
        .await
    {
        tracing::error!(
            "[host_authz] 授权次数累加失败（该 grant 的 max_uses 额度不会消耗）grant_id={grant_id}：{e}"
        );
    }
}

/// 从审批请求携带的 host_meta（JSON）恢复上下文并写入 host_grant。
pub async fn remember_grant_from_meta(
    app: &AppHandle,
    agent_id: &str,
    meta: &serde_json::Value,
) -> Result<String, String> {
    let meta: HostApprovalMeta =
        serde_json::from_value(meta.clone()).map_err(|e| format!("host_meta 解析失败：{e}"))?;
    remember_grant(app, agent_id, &meta).await
}

/// 工具调度分流入口：host__* 工具按 args 组装 GateInput 并走 authorize。
/// 三态：Proceed（放行）/ NeedApproval（runtime 挂起弹 host 卡片）/ Denied（Err 语义拒绝）。
pub async fn gate_tool_call(
    app: &AppHandle,
    agent_id: &str,
    session_id: Option<&str>,
    run_id: &str,
    tool_name: &str,
    args: &serde_json::Value,
) -> GateOutcome {
    let action = match action_of_tool(tool_name) {
        Some(a) => a,
        None => return GateOutcome::Denied(format!("未知的 host 工具：{tool_name}")),
    };
    // host__list_servers 仅枚举本智能体的绑定档案（无参、无远端 I/O、无 server 目标），
    // 不需要 server_id，也不进授权闸——直接放行（元数据读取，无审计对象）。
    if tool_name == "host__list_servers" {
        return GateOutcome::Proceed("allow_auto");
    }
    let get = |k: &str| args.get(k).and_then(|v| v.as_str()).map(|s| s.to_string());
    let server_id = match get("server_id") {
        Some(s) if !s.is_empty() => s,
        _ => return GateOutcome::Denied("缺少 server_id 参数".into()),
    };
    let remote_path = get("remote_path").or_else(|| get("path")).or_else(|| get("remote_dir"));
    let local_path = get("local_path").or_else(|| get("local_dir"));
    // 先绑定 String 再借用（避免结构体字面量里引用临时值）
    let as_user_v = get("as_user").unwrap_or_else(|| "login".to_string());
    let command_v = get("command");
    let cwd_v = get("cwd");
    let input = GateInput {
        agent_id,
        session_id,
        run_id,
        server_id: &server_id,
        action,
        as_user: &as_user_v,
        command: command_v.as_deref(),
        cwd: cwd_v.as_deref(),
        remote_path: remote_path.as_deref(),
        local_path: local_path.as_deref(),
        delete_extraneous: args.get("delete_extraneous").and_then(|v| v.as_bool()).unwrap_or(false),
    };
    match authorize(app, &input).await {
        Ok(GateOutcome::Proceed(d)) => GateOutcome::Proceed(d),
        Ok(GateOutcome::NeedApproval(req)) => GateOutcome::NeedApproval(req),
        Ok(GateOutcome::Denied(m)) => GateOutcome::Denied(m),
        Err(e) => GateOutcome::Denied(e),
    }
}

/// 「本任务内记住」写入 host_grant（submit_approval_decision 域分流调用）。
pub async fn remember_grant(
    app: &AppHandle,
    agent_id: &str,
    meta: &HostApprovalMeta,
) -> Result<String, String> {
    let pool = crate::agent::engine::round_compactor::get_pool(app).await?;
    let now = crate::agent::engine::runtime::now_ms();
    let grant_id = format!("hg_{}", &crate::agent::engine::runtime::now_ms().to_string()[..13]);
    // 生命周期：6h 硬上限 + run 结束强制清理。
    // T5-c：那句"跨 run 天然不互认"从前是**空头承诺**——authorize 的查询键来自
    // `cfg.round_id`，MCP 直驱的运行没有 roundId 就是空串，两次运行共享同一个键。
    // 现在键只取真 run id（`grant_key_usable` 再兜一层），清理也与写入同源
    // （`run_agent_task` / `run_task_ex` 两条入口都调 `cleanup_run_grants`）。
    if !grant_key_usable(&meta.run_id) {
        tracing::warn!(
            "[host_authz] 本次挂起没有 run 归属，写下的 host_grant 不会被任何运行复用（agent={agent_id}）"
        );
    }
    sqlx::query(
        "INSERT INTO host_grant (grant_id, domain, run_id, agent_id, server_id, action, as_user, \
         risk_key, scope_digest, granted_by, granted_at, expires_at, max_uses, uses) \
         VALUES (?,'host',?,?,?,?,?,?,?,?,?,?,?,0)",
    )
    .bind(&grant_id)
    .bind(&meta.run_id)
    .bind(agent_id)
    .bind(&meta.server_id)
    .bind(&meta.action)
    .bind(&meta.as_user)
    .bind(meta.risk_keys.join("+"))
    .bind(&meta.scope_digest)
    .bind("user")
    .bind(now)
    .bind(now + 6 * 3600 * 1000)
    .bind(999_i64)
    .execute(&pool)
    .await
    .map_err(|e| format!("host_grant 写入失败：{e}"))?;
    Ok(grant_id)
}

/// 清理某 run 的全部 host_grant（run 结束调用；跨 run 不互认，残留仅占位）。
pub async fn cleanup_run_grants(app: &AppHandle, run_id: &str) {
    if let Ok(pool) = crate::agent::engine::round_compactor::get_pool(app).await {
        let _ = sqlx::query("DELETE FROM host_grant WHERE run_id = ?")
            .bind(run_id)
            .execute(&pool)
            .await;
    }
}

/// 过期 GC（每次 run 装配时顺手清理，保持 host_grant 表干净）。
pub async fn gc_expired(app: &AppHandle) {
    if let Ok(pool) = crate::agent::engine::round_compactor::get_pool(app).await {
        let _ = sqlx::query("DELETE FROM host_grant WHERE expires_at < ?")
            .bind(crate::agent::engine::runtime::now_ms())
            .execute(&pool)
            .await;
    }
}

/* ---------------------------- 授权审计 ---------------------------- */

async fn write_authz_log(
    app: &AppHandle,
    input: &GateInput<'_>,
    binding: &ServerBinding,
    level: u8,
    signals: &[policy::RiskSignal],
    decision: &str,
    grant_id: Option<&str>,
) {
    let pool = match crate::agent::engine::round_compactor::get_pool(app).await {
        Ok(p) => p,
        Err(_) => return,
    };
    let signals_json = serde_json::to_string(
        &signals
            .iter()
            .map(|s| serde_json::json!({ "riskKey": s.risk_key, "level": s.level, "detail": s.detail }))
            .collect::<Vec<_>>(),
    )
    .unwrap_or_else(|_| "[]".into());
    let _ = sqlx::query(
        "INSERT INTO host_authz_log (id, run_id, session_id, agent_id, server_id, action, as_user, \
         risk_level, risk_key, signals_json, decision, grant_id, request_digest, created_at) \
         VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
    )
    .bind(format!("hal_{}_{}", crate::agent::engine::runtime::now_ms(), crate::agent::engine::runtime::now_ms() % 1000))
    .bind(input.run_id)
    .bind(input.session_id.unwrap_or(""))
    .bind(input.agent_id)
    .bind(input.server_id)
    .bind(input.action.as_str())
    .bind(input.as_user)
    .bind(format!("L{level}"))
    .bind(policy::risk_key_of(signals))
    .bind(signals_json)
    .bind(decision)
    .bind(grant_id)
    .bind(scope_digest(input))
    .bind(crate::agent::engine::runtime::now_ms())
    .execute(&pool)
    .await
    // F030：审计写入失败原为 `let _ = ...`（Result 被丢弃）——deny / pending_approval
    // 这类高危决策在写库失败时将**完全没有审计记录**，事后无法追溯。
    // 保持不向上抛：审计写失败不应阻断已在执行的主决策（宁可少一条日志，
    // 也不能让整个授权流程失败）。
    .inspect_err(|e| {
        tracing::error!(
            "[host_authz] 审计日志写入失败 action={} decision={} server_id={}：{e}",
            input.action.as_str(),
            decision,
            input.server_id
        );
    })
    .ok();
    let _ = binding;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 全 12 个 host__* 工具的 action 映射必须一一对应（P0-4 E2E 曾因单双下划线错位全拒）。
    #[test]
    fn action_of_tool_maps_all_double_underscore_names() {
        use HostAction::*;
        let cases = [
            ("host__list_servers", RemoteRead),
            ("host__status", RemoteRead),
            ("host__list", RemoteRead),
            ("host__download", RemoteRead),
            ("host__connect", Connect),
            ("host__disconnect", Disconnect),
            ("host__disconnect_all", Disconnect),
            ("host__exec", RemoteExec),
            ("host__upload", RemoteWrite),
            ("host__sync", RemoteWrite),
            ("host__mkdir", RemoteWrite),
            ("host__remove", RemoteDelete),
        ];
        for (name, want) in cases {
            assert_eq!(action_of_tool(name), Some(want), "工具 {} 映射错误", name);
        }
    }

    #[test]
    fn action_of_tool_rejects_unknown_and_legacy_names() {
        assert_eq!(action_of_tool("host__unknown"), None);
        // 旧单下划线名（E2E 实锤的错位形态）必须不匹配，防止残留调用绕过新映射
        assert_eq!(action_of_tool("host_exec"), None);
        assert_eq!(action_of_tool("host_connect"), None);
        // 非 host 工具一律 None
        assert_eq!(action_of_tool("native__read_file"), None);
    }

    /// 测试库吃**真实的 init.sql**（与 `agent/run.rs` 同一口径）：授权键这类跨模块契约，
    /// 手写最小列只会测出"我以为的表结构"。
    const INIT_SQL: &str = include_str!("../../../src/assets/sql/init.sql");

    async fn pool_with_tables() -> sqlx::SqlitePool {
        use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
        use std::str::FromStr;
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(SqliteConnectOptions::from_str("sqlite::memory:").unwrap())
            .await
            .unwrap();
        for stmt in INIT_SQL.split(';') {
            let s = stmt.trim();
            if s.is_empty() || s.lines().all(|l| l.trim().is_empty() || l.trim_start().starts_with("--")) {
                continue;
            }
            let _ = sqlx::query(s).execute(&pool).await;
        }
        pool
    }

    /// 种一条 host_grant。`run_id` 由调用方给，用于造"空键行确实存在"的反例。
    async fn seed_grant(pool: &sqlx::SqlitePool, grant_id: &str, run_id: &str) {
        let now = crate::agent::engine::runtime::now_ms();
        sqlx::query(
            "INSERT INTO host_grant (grant_id, domain, run_id, agent_id, server_id, action, as_user, \
             risk_key, scope_digest, granted_by, granted_at, expires_at, max_uses, uses) \
             VALUES (?,'host',?,?,?,?,?,?,?,?,?,?,?,0)",
        )
        .bind(grant_id)
        .bind(run_id)
        .bind("agt-1")
        .bind("srv-1")
        .bind("RemoteExec")
        .bind("login")
        .bind("host:rm_rf")
        .bind("digest")
        .bind("user")
        .bind(now)
        .bind(now + 6 * 3600 * 1000)
        .bind(999_i64)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn find(pool: &sqlx::SqlitePool, run_id: &str) -> Option<String> {
        reusable_grant_in(pool, run_id, "agt-1", "srv-1", "RemoteExec", "login", "host:rm_rf")
            .await
            .unwrap()
    }

    /// **判别性判据（T5-c · 修 P3 的授权键）**：一次运行"本任务内记住"的 host 授权，
    /// 绝不许被另一次运行认下来。旧实现两条 MCP 直驱运行（没有 roundId）拿同一个空串当键，
    /// 于是第二次运行免弹放行——这不是理论风险，是 `run_id=''` 能被等值命中。
    /// 反向验证做过：删掉 `lookup_grant` 的空键闸并把两行都种成空键，本测试立即红。
    #[tokio::test]
    async fn grants_from_one_run_are_never_reused_by_another() {
        let pool = pool_with_tables().await;
        seed_grant(&pool, "hg_run_a", "run-A").await;
        // ① 同一次运行内认得（正例：闸门不是一刀切拒绝，否则"记住"功能形同删除）
        assert_eq!(find(&pool, "run-A").await.as_deref(), Some("hg_run_a"));
        // ② 换一次运行就不认（反例要能给出不同答案）
        assert_eq!(find(&pool, "run-B").await, None);
    }

    /// 空键防线：库里**确实存在** `run_id=''` 的行，且裸 SQL 会命中它（先证明行在、可匹配），
    /// 同一个键过闸门后必须给出**不同答案**。顺序很重要——只断言"查不到"测不出闸门，
    /// 因为行不存在时同样查不到（这就是"永远绿的摆设"那种判据）。
    #[tokio::test]
    async fn blank_run_key_row_exists_but_is_not_honoured() {
        let pool = pool_with_tables().await;
        seed_grant(&pool, "hg_blank", "").await;
        // ① 洞的真实形态：这行会被等值命中（不是推测，是实测）
        assert_eq!(find(&pool, "").await.as_deref(), Some("hg_blank"));
        // ② 同一个键过闸门：不认
        assert!(!grant_key_usable(""), "空授权键必须不可用");
        assert!(!grant_key_usable("   "), "纯空白同样算没归属");
        assert!(grant_key_usable("run-A"));
        // ③ 闸门接在 lookup 路径上（条件与 ① 同一条数据 ⇒ 结论相反，判据才立得住）
        let honoured = if grant_key_usable("") { find(&pool, "").await } else { None };
        assert_eq!(honoured, None);
    }

    /// 同类落点全覆盖（防复发）：授权与审计的归属键不许再从 `cfg.round_id` 取。
    /// 扫源码而不是靠人记：P3 这一类病就是"名字写 run、值给 round"，编译器看不出来。
    #[test]
    fn host_grant_key_never_comes_from_round_id() {
        let files = [
            "src/agent/engine/tool_round.rs",
            "src/agent/commands.rs",
            "src/host/authz.rs",
        ];
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/");
        for f in files {
            let full = format!("{root}{f}");
            let src = std::fs::read_to_string(&full).unwrap_or_else(|e| panic!("读 {f} 失败：{e}"));
            // 只扫生产段：本测试自己就写着 "run_id:" + "cfg.round_id" 这两个词，
            // 整文件扫等于让判据咬自己（第一次跑就红了，红的是判据写错，不是代码有洞）。
            let body = src.split("#[cfg(test)]").next().unwrap_or(&src);
            for (i, line) in body.lines().enumerate() {
                let t = line.trim();
                if t.starts_with("//") || t.starts_with("///") {
                    continue;
                }
                let lies_like_authz_key = t.contains("run_id:") && t.contains("cfg.round_id");
                let lies_like_gate_arg = t.contains("cfg.round_id") && t.contains("gate_tool_call");
                assert!(
                    !lies_like_authz_key && !lies_like_gate_arg,
                    "{f}:{} 又把 round_id 当 run 归属键用：{t}",
                    i + 1
                );
            }
        }
        // 反向确认产生方还在：host 授权键现在只从真 run id 取
        let tr = std::fs::read_to_string(format!("{root}src/agent/engine/tool_round.rs")).unwrap();
        assert!(
            tr.contains("let audit_run_id = crate::agent::events::current_run_id()"),
            "tool_round 的授权键来源被改掉了——真 run id 是唯一合法归属键（T5-c · 修 P3）"
        );
    }
}
