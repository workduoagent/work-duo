//! WorkDuo 内建 MCP Server（自测闭环用）。
//!
//! 让 WorkDuo 自身成为标准 MCP Server，无需任何外部 sidecar / Node 进程。
//! 复用 `squad_api_server.rs` 的手写极简 HTTP 骨架（零新增网络依赖），
//! 在 `127.0.0.1:<port>` 暴露 MCP Streamable HTTP 端点（`POST /mcp`，可选 `GET /mcp` SSE）。
//!
//! 工具分三层：
//! - 引擎层（Rust 直调，无需前端）：`agent_run_task` / `agent_get_status` /
//!   `agent_wait_task` / `agent_get_run_logs`
//! - 模块发现层（Rust 直读 workduo.db，零业务副作用，供自测驱动方「看到可选集」后智能选值）：
//!   `agent_list_models` / `agent_list_skills` / `agent_list_mcps` / `agent_list_mcp_tools` /
//!   `agent_list_plugins` / `agent_list_kbs` / `agent_list_scenarios`
//! - UI 意图层（派发到前端真实 handler，走完整 Tauri2 全流程，所有操作留痕、可经 UI 抽查）：
//!   `agent_ui_create` / `agent_ui_update` / `agent_ui_delete` / `agent_ui_get` / `agent_ui_list`
//!   + 插件模块 `plugin_*`（百宝箱→插件：增删改查/启用/试跑/提取头注/执行日志）
//!   + 知识库模块 `kb_*`（创建/编辑/删除/列资产/新增文件/导入/建文件夹/移除/重建索引）
//!   + 记忆宫殿模块 `memory_*`（设置→记忆宫殿：锚定/更新/删除/召回/蒸馏候选/热力图）
//!
//! UI 意图工具经 Tauri 事件 `mcp:intent` 派发到前端 `mcpBridge`，
//! 前端用 `invoke('mcp_resolve_result', {id, ok, data})` 回传结果。
//!
//! 开关 `mcp_server_enabled`、端口 `mcp_server_port` 存于 app_config（默认启用、端口 18755），
//! 每次请求实时读取端口；开关变更需重启服务（与 squad_api_server 一致）。

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde_json::{json, Map, Value};
use sqlx::{Column, Row, TypeInfo};
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_sql::DbInstances;
use tauri_plugin_sql::DbPool;

use crate::agent::commands;
use crate::agent::events;
use crate::agent::engine::runtime::AgentRuntime;
use crate::agent::squad::squad_orchestrator::{run_squad_task, SquadContractTask};
use crate::logging;

/// 解析 MCP squad 工具的目标会话：显式 sessionId 优先；否则取该小分队最新会话
/// （优先 running，回退任意最新）。返回 None 表示找不到可操作会话。
async fn resolve_mcp_session_id(
    app: &AppHandle,
    args: &Value,
) -> Option<String> {
    if let Some(sid) = args
        .get("sessionId")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        return Some(sid);
    }
    let squad_key = args.get("squadId").and_then(|v| v.as_str())?;
    if squad_key.trim().is_empty() {
        return None;
    }
    let pool = get_pool(app).await.ok()?;
    let squad_id = sqlx::query_scalar::<_, String>(
        "SELECT id FROM agent_squad WHERE id = ?1 OR unique_id = ?1 LIMIT 1",
    )
    .bind(squad_key.trim())
    .fetch_optional(&pool)
    .await
    .ok()
    .flatten()?;
    // running 优先（插话/广播只在活跃会话有意义），否则取最新会话（决议/导出可对 paused/latest 操作）。
    for where_clause in [
        "squad_id = ?1 AND status = 'running'",
        "squad_id = ?1",
    ] {
        let sql = format!(
            "SELECT id FROM agent_squad_session WHERE {where_clause} ORDER BY created_at DESC LIMIT 1"
        );
        if let Some(sid) = sqlx::query_scalar::<_, String>(&sql)
            .bind(&squad_id)
            .fetch_optional(&pool)
            .await
            .ok()
            .flatten()
        {
            return Some(sid);
        }
    }
    None
}

/// 待前端回传的 UI 意图请求：`request_id -> oneshot sender`。
type PendingMap = HashMap<String, tokio::sync::oneshot::Sender<Value>>;

static PENDING: OnceLock<Mutex<PendingMap>> = OnceLock::new();
static SESSIONS: OnceLock<Mutex<std::collections::HashSet<String>>> = OnceLock::new();
static REQ_COUNTER: OnceLock<std::sync::atomic::AtomicU64> = OnceLock::new();

fn pending() -> &'static Mutex<PendingMap> {
    PENDING.get_or_init(|| Mutex::new(HashMap::new()))
}
fn sessions() -> &'static Mutex<std::collections::HashSet<String>> {
    SESSIONS.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}
fn req_counter() -> &'static std::sync::atomic::AtomicU64 {
    REQ_COUNTER.get_or_init(|| std::sync::atomic::AtomicU64::new(1))
}

fn next_req_id() -> String {
    let n = req_counter().fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    format!("wd-{}-{}", chrono::Local::now().timestamp_millis(), n)
}

/// 会话滚动压缩状态 + 成本观测（全量扩展轮补口，2026-09-24）：
/// 此前压缩只有日志/文件可看，MCP 层无查询口——上下文压缩测试不可观测。
/// 数据源：agent_conversation_session 单行（total_turns/summary_round_count/summary/tokens/project_id）。
async fn session_compact_status(app: &AppHandle, args: &Value) -> Value {
    let sid = args
        .get("sessionId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if sid.is_empty() {
        return json!({ "ok": false, "error": "缺少 sessionId" });
    }
    let pool = match get_pool(app).await {
        Ok(p) => p,
        Err(e) => return json!({ "ok": false, "error": e }),
    };
    let row = sqlx::query(
        "SELECT total_turns, summary_round_count, summary, total_prompt_tokens, total_completion_tokens, tools_tokens, project_id FROM agent_conversation_session WHERE id = ?",
    )
    .bind(&sid)
    .fetch_optional(&pool)
    .await;
    let row = match row {
        Ok(r) => r,
        Err(e) => return json!({ "ok": false, "error": format!("查询会话失败: {e}") }),
    };
    let Some(r) = row else {
        return json!({ "ok": false, "error": "会话不存在" });
    };
    let total_turns: i64 = r.try_get("total_turns").unwrap_or(0);
    let summary_round_count: i64 = r.try_get("summary_round_count").unwrap_or(0);
    let pending = (total_turns - summary_round_count).max(0);
    let summary: Option<String> = r.try_get("summary").ok().flatten();
    let prompt_tokens: i64 = r.try_get("total_prompt_tokens").unwrap_or(0);
    let completion_tokens: i64 = r.try_get("total_completion_tokens").unwrap_or(0);
    let tools_tokens: i64 = r.try_get("tools_tokens").unwrap_or(0);
    let project_id: Option<String> = r.try_get("project_id").ok().flatten();
    // 滚动压缩阈值与 round_compactor::CompactorConfig 默认一致（每 5 轮触发）
    const TRIGGER_THRESHOLD: i64 = 5;
    json!({
        "ok": true,
        "sessionId": sid,
        "totalTurns": total_turns,
        "summaryRoundCount": summary_round_count,
        "pendingUncompacted": pending,
        "triggerThreshold": TRIGGER_THRESHOLD,
        "willTriggerNext": pending >= TRIGGER_THRESHOLD,
        "summaryChars": summary.as_ref().map(|s| s.chars().count()).unwrap_or(0),
        "tokens": {
            "prompt": prompt_tokens,
            "completion": completion_tokens,
            "tools": tools_tokens,
        },
        "projectBound": project_id.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false),
        "note": "pendingUncompacted 达到 triggerThreshold 时后台压缩触发；projectBound=false 时 .wd_mem/sessions 文件轨不落盘（仅 DB 轨）",
    })
}

/// 从 app_config 读取数据库池（与 squad_api_server 同款）。
async fn get_pool(app: &AppHandle) -> Result<sqlx::SqlitePool, String> {
    let instances = app.state::<DbInstances>();
    let guard = instances.0.read().await;
    let db_pool = guard
        .get("sqlite:workduo.db")
        .ok_or_else(|| "数据库未连接（sqlite:workduo.db）".to_string())?;
    match db_pool {
        DbPool::Sqlite(p) => Ok(p.clone()),
    }
}

async fn read_cfg(pool: &sqlx::SqlitePool, key: &str) -> Option<String> {
    let row = sqlx::query("SELECT value FROM app_config WHERE key = ?")
        .bind(key)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()?;
    row.try_get::<Option<String>, _>("value").ok().flatten()
}

/// 通用只读查询：把任意 SELECT 的结果行按列名映射为 JSON 对象数组。
/// 仅用于自测闭环的「模块发现」工具，零业务副作用。
async fn fetch_rows(app: &AppHandle, sql: &str, binds: &[String]) -> Value {
    let pool = match get_pool(app).await {
        Ok(p) => p,
        Err(e) => return json!({ "error": e }),
    };
    let mut q = sqlx::query(sql);
    for b in binds {
        q = q.bind(b.clone());
    }
    match q.fetch_all(&pool).await {
        Ok(rows) => {
            let mut out: Vec<Value> = Vec::with_capacity(rows.len());
            for row in &rows {
                let mut obj = Map::new();
                for col in row.columns() {
                    let name = col.name().to_string();
                    let v = column_value(row, col);
                    obj.insert(name, v);
                }
                out.push(Value::Object(obj));
            }
            json!({ "rows": out, "count": out.len() })
        }
        Err(e) => json!({ "error": format!("查询失败: {e}") }),
    }
}

/// 把单个 Sqlite 列值转为 JSON（按列类型分派，未知类型回退 Null）。
/// 表达式列（COUNT(*)/聚合/别名）的 type_info 常为 "NULL"，须按值试取（2026-09-30 修复）。
fn column_value(row: &sqlx::sqlite::SqliteRow, col: &sqlx::sqlite::SqliteColumn) -> Value {
    let name = col.name().to_string();
    let key = name.as_str();
    let tname = col.type_info().name();
    match tname {
        "INTEGER" => row
            .try_get::<Option<i64>, _>(key)
            .ok()
            .flatten()
            .map(|n| Value::Number(n.into()))
            .unwrap_or(Value::Null),
        // 表达式列兜底：依次试 i64 / f64 / String / bool，全失败才 Null
        "NULL" | "ANY" => {
            if let Ok(Some(n)) = row.try_get::<Option<i64>, _>(key) {
                return Value::Number(n.into());
            }
            if let Ok(Some(f)) = row.try_get::<Option<f64>, _>(key) {
                return serde_json::Number::from_f64(f).map(Value::Number).unwrap_or(Value::Null);
            }
            if let Ok(Some(s)) = row.try_get::<Option<String>, _>(key) {
                return Value::String(s);
            }
            if let Ok(Some(b)) = row.try_get::<Option<bool>, _>(key) {
                return Value::Bool(b);
            }
            Value::Null
        }
        "REAL" => row
            .try_get::<Option<f64>, _>(key)
            .ok()
            .flatten()
            .and_then(|f| serde_json::Number::from_f64(f).map(Value::Number))
            .unwrap_or(Value::Null),
        "TEXT" => row
            .try_get::<Option<String>, _>(key)
            .ok()
            .flatten()
            .map(Value::String)
            .unwrap_or(Value::Null),
        "BLOB" => row
            .try_get::<Option<Vec<u8>>, _>(key)
            .ok()
            .flatten()
            .and_then(|b| String::from_utf8(b).ok())
            .map(Value::String)
            .unwrap_or(Value::Null),
        _ => Value::Null,
    }
}

/// 启动内建 MCP Server（在 app setup 中调用，独立 std 线程）。
pub fn start_mcp_server(app: AppHandle) {
    std::thread::spawn(move || {
        let (enabled, port, bind_addr, local_trust) = tauri::async_runtime::block_on(async {
            let pool = match get_pool(&app).await {
                Ok(p) => p,
                Err(_) => return (true, 18755u16, "127.0.0.1".to_string(), true), // 未就绪时按默认启用
            };
            let enabled = read_cfg(&pool, "mcp_server_enabled")
                .await
                .as_deref()
                != Some("false");
            let port = read_cfg(&pool, "mcp_server_port")
                .await
                .and_then(|s| s.parse::<u16>().ok())
                .unwrap_or(18755);
            // F001 信任协议：监听地址默认 0.0.0.0（内网互通，外部请求强制设备凭证）；显式设 127.0.0.1 才回环
            let bind_addr = match read_cfg(&pool, "mcp_bind_addr").await.as_deref() {
                Some("127.0.0.1") => "127.0.0.1".to_string(),
                _ => "0.0.0.0".to_string(),
            };
            let local_trust = read_cfg(&pool, "mcp_local_trust").await.as_deref() != Some("false");
            (enabled, port, bind_addr, local_trust)
        });

        if !enabled {
            tracing::info!("[mcp] 内建 MCP Server 未启用（app_config.mcp_server_enabled != 'true'），跳过监听");
            return;
        }

        // F001 信任协议：确保存在「本机默认」配对设备，并把明文 token 写入用户目录文件
        //（本机编码工具可直读显式携带；本机信任开启时回环请求亦可免凭证）。
        if let Err(e) = tauri::async_runtime::block_on(ensure_default_device(&app)) {
            tracing::warn!("[mcp] 本机默认设备初始化失败（鉴权仍生效，仅缺默认设备）：{e}");
        }

        let addr = format!("{bind_addr}:{port}");
        let listener = match TcpListener::bind(&addr) {
            Ok(l) => l,
            Err(e) => {
                tracing::error!("[mcp] 无法绑定 {addr}：{e}");
                return;
            }
        };
        tracing::info!("[mcp] WorkDuo 内建 MCP Server 已启动：{addr}/mcp（本机信任={local_trust}）");
        for stream in listener.incoming() {
            match stream {
                Ok(s) => {
                    let app2 = app.clone();
                    std::thread::spawn(move || handle_conn(s, app2, local_trust));
                }
                Err(e) => tracing::info!("[mcp] accept 错误：{e}"),
            }
        }
    });
}

/// 处理单个 HTTP 连接。
fn handle_conn(mut stream: TcpStream, app: AppHandle, local_trust: bool) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));

    let request = {
        let mut reader = BufReader::new(&stream);
        let mut first_line = String::new();
        if reader.read_line(&mut first_line).is_err() {
            return;
        }
        let parts: Vec<&str> = first_line.split_whitespace().collect();
        if parts.len() < 2 {
            return;
        }
        let method = parts[0].to_string();
        let path = parts[1].to_string();

        let mut headers: HashMap<String, String> = HashMap::new();
        let mut content_length = 0usize;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).is_err() {
                break;
            }
            let l = line.trim_end();
            if l.is_empty() {
                break;
            }
            if let Some(idx) = l.find(':') {
                let k = l[..idx].trim().to_lowercase();
                let v = l[idx + 1..].trim().to_string();
                if k == "content-length" {
                    content_length = v.parse().unwrap_or(0);
                }
                headers.insert(k, v);
            }
        }

        let mut body = vec![0u8; content_length];
        if content_length > 0 {
            if reader.read_exact(&mut body).is_err() {
                return;
            }
        }
        (method, path, headers, body)
    };

    let (method, path, headers, body) = request;
    let is_loopback = stream.peer_addr().map(|a| a.ip().is_loopback()).unwrap_or(false);

    // F001 信任协议：/pair 配对端点——唯一免鉴权入口（配对本身产出凭证），凭 6 位码换设备专属 Token。
    if path == "/pair" {
        if method != "POST" {
            let _ = stream.write_all(
                b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            return;
        }
        match tauri::async_runtime::block_on(handle_pair(&app, &body)) {
            Ok(v) => write_json(&mut stream, "200 OK", &v),
            Err((status, msg)) => {
                tracing::warn!("[mcp] 配对失败：{msg}（peer loopback={is_loopback}）");
                write_json(&mut stream, status, &json!({ "ok": false, "error": msg }));
            }
        }
        return;
    }

    if path != "/mcp" {
        let _ = stream.write_all(
            b"HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: 20\r\nConnection: close\r\n\r\n{\"error\":\"not found\"}",
        );
        return;
    }

    // F001 鉴权闸门：Bearer 命中已配对设备 → 放行（记 last_seen）；
    // 无凭证时——带 Origin 头（浏览器页面，无法静默抑制）一律 403；
    // 本机回环且本机信任开启 → 放行（既有本机编码工具零改造）；其余 401。
    match tauri::async_runtime::block_on(authorize(&app, &headers, is_loopback, local_trust)) {
        Access::Device(id) => {
            tauri::async_runtime::block_on(async {
                if let Ok(pool) = get_pool(&app).await {
                    let _ = sqlx::query("UPDATE mcp_paired_device SET last_seen = ? WHERE id = ?")
                        .bind(now_ms())
                        .bind(&id)
                        .execute(&pool)
                        .await;
                }
            });
        }
        Access::LocalTrust => {}
        Access::Deny => {
            let status = if headers.contains_key("origin") {
                "403 Forbidden"
            } else {
                "401 Unauthorized"
            };
            tracing::warn!(
                "[mcp] 拒绝未授权请求：status={status} path={path} loopback={is_loopback}"
            );
            write_json(
                &mut stream,
                status,
                &json!({ "error": "unauthorized", "hint": "请在 WorkDuo 设置→安全中心 完成设备配对" }),
            );
            return;
        }
    }

    if method == "GET" {
        // MCP Streamable HTTP：GET 用于服务端→客户端 SSE 通道，保持打开并心跳。
        let _ = stream.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\n\r\n: mcp-connected\r\n\r\n",
        );
        let mut elapsed = Duration::from_secs(0);
        while elapsed < Duration::from_secs(60) {
            std::thread::sleep(Duration::from_secs(5));
            elapsed += Duration::from_secs(5);
            if stream.write_all(b": hb\r\n\r\n").is_err() {
                break;
            }
        }
        return;
    }

    if method != "POST" {
        let _ = stream.write_all(
            b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        return;
    }

    let accept = headers.get("accept").cloned().unwrap_or_default();
    let use_sse = accept.to_lowercase().contains("text/event-stream");
    let session_id = headers.get("mcp-session-id").cloned();

    let resp: Option<(Value, Option<String>)> = tauri::async_runtime::block_on(async {
        let body_str = String::from_utf8_lossy(&body);
        let parsed: Value = match serde_json::from_str(&body_str) {
            Ok(v) => v,
            Err(e) => {
                return Some((
                    json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":format!("parse error: {e}")}}),
                    session_id.clone(),
                ))
            }
        };
        if parsed.is_array() {
            let mut out = Vec::new();
            if let Some(arr) = parsed.as_array() {
                for item in arr {
                    if let Some((r, _)) = handle_jsonrpc(&app, item, session_id.as_deref()).await {
                        out.push(r);
                    }
                }
            }
            Some((Value::Array(out), session_id.clone()))
        } else {
            handle_jsonrpc(&app, &parsed, session_id.as_deref()).await
        }
    });

    match resp {
        Some((json_resp, sess)) => {
            let body = serde_json::to_vec(&json_resp).unwrap_or_default();
            let session_header = sess
                .as_ref()
                .map(|s| format!("Mcp-Session-Id: {s}\r\n"))
                .unwrap_or_default();
            if use_sse {
                let payload =
                    format!("event: message\r\ndata: {}\r\n\r\n", String::from_utf8_lossy(&body));
                let resp_str = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n{session_header}\r\n{payload}"
                );
                let _ = stream.write_all(resp_str.as_bytes());
            } else {
                // 修复：头部严格以单个 \r\n\r\n 结尾，避免多余 CRLF 前缀导致 Content-Length
                // 与实际实体字节数不一致（严格客户端按 Content-Length 截断 → JSON 被腰斩、解析失败）。
                let mut head = String::from("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n");
                head.push_str(&format!("Content-Length: {}\r\n", body.len()));
                head.push_str("Connection: close\r\n");
                if let Some(s) = &sess {
                    head.push_str(&format!("Mcp-Session-Id: {s}\r\n"));
                }
                head.push_str("\r\n");
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
            }
        }
        None => {
            // 通知类（如 notifications/initialized），无响应
            let _ = stream.write_all(
                b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    }
}

/// 处理单条 JSON-RPC 请求；返回 `Some((响应, 需回传的 session id))` 或 `None`（通知，无响应）。
async fn handle_jsonrpc(app: &AppHandle, req: &Value, session_id: Option<&str>) -> Option<(Value, Option<String>)> {
    let method = req.get("method").and_then(|v| v.as_str())?;
    let id = req.get("id").cloned();
    let params = req.get("params").cloned().unwrap_or(Value::Null);

    match method {
        "initialize" => {
            let proto = params
                .get("protocolVersion")
                .and_then(|v| v.as_str())
                .unwrap_or("2024-11-05")
                .to_string();
            let new_session = next_req_id();
            sessions().lock().unwrap_or_else(|e| e.into_inner()).insert(new_session.clone());
            Some((
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": proto,
                        "capabilities": { "tools": {} },
                        "serverInfo": { "name": "workduo-mcp", "version": "0.1.0" }
                    }
                }),
                Some(new_session),
            ))
        }
        "notifications/initialized" | "initialized" => None,
        "ping" => Some((json!({"jsonrpc":"2.0","id":id,"result":{}}), session_id.map(|s| s.to_string()))),
        "tools/list" => Some((
            json!({ "jsonrpc": "2.0", "id": id, "result": { "tools": tools_list() } }),
            session_id.map(|s| s.to_string()),
        )),
        "tools/call" => {
            let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or(Value::Null);
            let result = call_tool(app, name, &args).await;
            Some((
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "content": [ { "type": "text", "text": serde_json::to_string(&result).unwrap_or_default() } ],
                        "isError": result
                            .get("error")
                            .and_then(|v| v.as_str())
                            .map(|e| !e.is_empty())
                            .unwrap_or(false)
                    }
                }),
                session_id.map(|s| s.to_string()),
            ))
        }
        _ => Some((
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("method not found: {method}") }
            }),
            session_id.map(|s| s.to_string()),
        )),
    }
}

/// `agent_get_run_progress` 取「最近一次工具调用名」的键名判据。
///
/// 这里原本写的是 `step.tool_name`，而 `types::ToolStep` 带
/// `#[serde(rename_all = "camelCase")]` → 实际键名是 `toolName`，于是 `lastTool` **恒为空串**。
/// 工具描述明写"lastTool=最近一次工具调用名"，外部驱动照描述判"卡在哪条工具上"就永远读不到
/// （2026-12-04 写 T5-b 探针时踩到：被迫改从 `agent_get_run_trace` 的 events 自己找）。
/// 保留 `tool_name` 作兜底只服务历史归档轨迹，不作现行键名。
/// 单测拿**真实序列化出来的 `ToolStep`** 断言，字段改名会当场红。
fn last_tool_of(payload: Option<&Value>) -> Option<String> {
    let step = payload?.get("step")?;
    step.get("toolName")
        .or_else(|| step.get("tool_name"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

/// 执行具体工具调用。
async fn call_tool(app: &AppHandle, name: &str, args: &Value) -> Value {
    match name {
        "agent_run_task" => {
            let rt = app.state::<AgentRuntime>();
            let input: commands::RunAgentTaskInput = match merge_input(args) {
                Ok(i) => i,
                Err(e) => return json!({"error": format!("参数错误: {e}")}),
            };
            match commands::run_task_ex(app.clone(), rt, input).await {
                Ok(run_id) => json!({ "run_id": run_id }),
                Err(e) => json!({ "error": e }),
            }
        }
        "agent_get_status" => {
            let rt = app.state::<AgentRuntime>();
            let run_id = args.get("run_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            match commands::get_status_detail(app.clone(), rt, run_id).await {
                Ok(r) => json!(r),
                Err(e) => json!({ "error": e }),
            }
        }
        "agent_wait_task" => {
            let rt = app.state::<AgentRuntime>();
            let run_id = args.get("run_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let timeout_ms = args.get("timeout_ms").and_then(|v| v.as_u64());
            match commands::wait_task_interactive(app.clone(), rt, run_id, timeout_ms).await {
                Ok(r) => json!(r),
                Err(e) => json!({ "error": e }),
            }
        }
        "agent_wait_for_state" => {
            let rt = app.state::<AgentRuntime>();
            let run_id = args.get("run_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let timeout_ms = args.get("timeout_ms").and_then(|v| v.as_u64());
            match commands::wait_for_state_change(app.clone(), rt, run_id, timeout_ms).await {
                Ok(r) => json!(r),
                Err(e) => json!({ "error": e }),
            }
        }
        "agent_submit_approval" => {
            let rt = app.state::<AgentRuntime>();
            let agent_id = args.get("agentId").and_then(|v| v.as_str()).map(|s| s.to_string());
            let decision: crate::agent::hitl::approval::ApprovalDecisionInput = match serde_json::from_value(args.clone()) {
                Ok(i) => i,
                Err(e) => return json!({ "error": format!("参数错误: {e}") }),
            };
            match commands::submit_approval_decision(app.clone(), rt, agent_id, decision).await {
                Ok(ok) => json!({ "ok": ok }),
                Err(e) => json!({ "error": e }),
            }
        }
        "agent_submit_plan_decision" => {
            let rt = app.state::<AgentRuntime>();
            let agent_id = args.get("agentId").and_then(|v| v.as_str()).map(|s| s.to_string());
            let decision: commands::SubmitPlanApprovalInput = match serde_json::from_value(args.clone()) {
                Ok(i) => i,
                Err(e) => return json!({ "error": format!("参数错误: {e}") }),
            };
            match commands::submit_plan_decision(rt, agent_id, decision).await {
                Ok(ok) => json!({ "ok": ok }),
                Err(e) => json!({ "error": e }),
            }
        }
        "agent_submit_recovery_decision" => {
            // 20260922：补齐恢复决策的 MCP 封装——此前步骤失败重试耗尽进入恢复门禁后，
            // 外部 Agent 无任何工具可放行（get_status 也不透出），run 永久卡死。
            let rt = app.state::<AgentRuntime>();
            let agent_id = args.get("agentId").and_then(|v| v.as_str()).map(|s| s.to_string());
            let input: commands::ResolveSubtaskInput = match serde_json::from_value(args.clone()) {
                Ok(i) => i,
                Err(e) => return json!({ "error": format!("参数错误: {e}") }),
            };
            match commands::resolve_subtask(rt, agent_id, input).await {
                Ok(ok) => json!({ "ok": ok }),
                Err(e) => json!({ "error": e }),
            }
        }
        "agent_cancel_task" => {
            let rt = app.state::<AgentRuntime>();
            let agent_id = args.get("agentId").and_then(|v| v.as_str()).map(|s| s.to_string());
            match commands::cancel_agent_task(rt, agent_id).await {
                Ok(_) => json!({ "ok": true }),
                Err(e) => json!({ "error": e }),
            }
        }
        "agent_submit_guidance" => {
            // T5-b：运行中追加引导。与前端输入框共用 commands::enqueue_run_guidance 一条实现，
            // 只有 source 不同（审计表里要分得清这句话是谁发的）。
            let rt = app.state::<AgentRuntime>();
            let agent_id = args.get("agentId").and_then(|v| v.as_str()).map(|s| s.to_string());
            let content = args.get("content").and_then(|v| v.as_str()).unwrap_or("");
            match commands::enqueue_run_guidance(
                app,
                rt.inner(),
                agent_id.as_deref(),
                content,
                crate::agent::engine::guidance::inject_source::MCP,
            )
            .await
            {
                Ok(r) => json!(r),
                Err(e) => json!({ "error": e }),
            }
        }
        // T5-c 断点续跑：判定与执行两个入口，与前端运行记录页共用 commands 里同一条实现
        // （通道不对等是本期要治的病：能看不能续的外部控制面只是半个产品）。
        "agent_check_resume" => {
            let run_id = args.get("run_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            match commands::check_run_resume(app.clone(), run_id).await {
                Ok(r) => json!(r),
                Err(e) => json!({ "error": e }),
            }
        }
        "agent_resume" => {
            let rt = app.state::<AgentRuntime>();
            let run_id = args.get("run_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            match commands::resume_run(app.clone(), rt, run_id).await {
                Ok(new_run) => json!({ "run_id": new_run }),
                Err(e) => json!({ "error": e }),
            }
        }
        "agent_get_run_logs" => {
            let cursor = args.get("cursor").and_then(|v| v.as_u64()).map(|n| n as usize);
            let since_ts = args.get("since_ts").and_then(|v| v.as_str()).map(|s| s.to_string());
            let level = args.get("level").and_then(|v| v.as_str()).map(|s| s.to_string());
            let limit = args.get("limit").and_then(|v| v.as_u64()).map(|n| n as usize);
            match logging::get_run_logs(app.clone(), cursor, since_ts, level, limit) {
                Ok(lines) => json!({ "lines": lines }),
                Err(e) => json!({ "error": e }),
            }
        }
        "agent_get_run_trace" => {
            // 自测闭环：取出指定 run 的完整轨迹缓冲（事件列表 + 累计思考 + 累计正文）。
            // #8 per-run：必须指定 run_id（由 run_task_ex 返回），从 HashMap 取该 run 的独立桶，
            // 并发 run 互不串台。未带 run_id 时退化为取空桶（不会误读其他 run 的数据）。
            // get_run_logs 只回 Rust tracing 日志、不含思考/轨迹/正文；本工具补上事件流视角，
            // 用于判断「整链哪里断」：plan / step / tool / intent / status / task_done 全在 events，
            // 思考过程在 thinking，正文回复在 reply。
            // 台账 D4-1：内存桶 miss（重启/被 128 上限淘汰）时回退查 agent_run_trace 落盘归档
            // ——同一工具即获得「历史回放」能力，调用方无感知。
            let run_id = args.get("run_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let trace = {
                let mem = events::get_trace(&run_id);
                let empty = mem
                    .get("events")
                    .and_then(|v| v.as_array())
                    .map(|a| a.is_empty())
                    .unwrap_or(true);
                if empty {
                    match events::get_trace_from_db(app, &run_id).await {
                        Some(db_trace) => db_trace,
                        None => mem,
                    }
                } else {
                    mem
                }
            };
            json!({ "run_id": run_id, "trace": trace })
        }
        "agent_get_run_history" => {
            // 台账 D4-2：历史 run 归档索引——session/agent 过滤 + started_at 倒序。
            // 与 agent_get_run_trace（完整时间线）配套：先选 run，再回放。
            use sqlx::Row;
            let session_id = args.get("session_id").and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty());
            let agent_id = args.get("agent_id").and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty());
            if session_id.is_none() && agent_id.is_none() {
                return json!({ "error": "session_id 与 agent_id 至少传一个（防止全表扫描）" });
            }
            let limit = args
                .get("limit")
                .and_then(|v| v.as_u64())
                .map(|n| n.clamp(1, 100))
                .unwrap_or(20);
            let pool = match crate::agent::engine::round_compactor::get_pool(app).await {
                Ok(p) => p,
                Err(e) => return json!({ "error": format!("取池失败：{e}") }),
            };
            let mut sql = String::from(
                "SELECT run_id, agent_id, session_id, started_at, finished_at, reply, prompt_tokens, completion_tokens, events_json \
                 FROM agent_run_trace WHERE ",
            );
            let mut conditions: Vec<String> = Vec::new();
            if session_id.is_some() {
                conditions.push("session_id = ?".into());
            }
            if agent_id.is_some() {
                conditions.push("agent_id = ?".into());
            }
            sql.push_str(&conditions.join(" AND "));
            sql.push_str(" ORDER BY started_at DESC LIMIT ");
            sql.push_str(&limit.to_string());
            let mut q = sqlx::query(&sql);
            if let Some(s) = session_id {
                q = q.bind(s);
            }
            if let Some(a) = agent_id {
                q = q.bind(a);
            }
            match q.fetch_all(&pool).await {
                Ok(rows) => {
                    let items: Vec<serde_json::Value> = rows
                        .iter()
                        .map(|r| {
                            let reply: String = r.try_get::<Option<String>, _>("reply").ok().flatten().unwrap_or_default();
                            let first_line = reply.lines().next().unwrap_or("").to_string();
                            let events_json: String = r
                                .try_get::<Option<String>, _>("events_json")
                                .ok()
                                .flatten()
                                .unwrap_or_default();
                            let event_count = events_json.matches("\"type\"").count();
                            json!({
                                "run_id": r.try_get::<String, _>("run_id").unwrap_or_default(),
                                "agent_id": r.try_get::<Option<String>, _>("agent_id").ok().flatten(),
                                "session_id": r.try_get::<Option<String>, _>("session_id").ok().flatten(),
                                "started_at": r.try_get::<Option<i64>, _>("started_at").ok().flatten(),
                                "finished_at": r.try_get::<i64, _>("finished_at").unwrap_or(0),
                                "reply_head": first_line.chars().take(120).collect::<String>(),
                                "prompt_tokens": r.try_get::<Option<i64>, _>("prompt_tokens").ok().flatten().unwrap_or(0),
                                "completion_tokens": r.try_get::<Option<i64>, _>("completion_tokens").ok().flatten().unwrap_or(0),
                                "event_count": event_count,
                            })
                        })
                        .collect();
                    json!({ "items": items, "count": items.len() })
                }
                Err(e) => json!({ "error": format!("查询失败：{e}") }),
            }
        }
        "agent_session_compact_status" => session_compact_status(app, &args).await,
        "agent_get_run_progress" => {
            // P2-1（2026-09-23）：长任务进度观测——外部驱动轮询这个而非干等。
            // 数据源：run_registry（status/started_at/agentId）+ per-run trace 事件流推导
            // 当前步骤（step_started/finished 的 plan.{step,total,title}）与最近工具（tool_started 的 step.tool_name）。
            let run_id = args.get("run_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let rt = app.state::<AgentRuntime>();
            let (status, started_at, agent_id) = {
                let reg = rt.run_registry.lock().await;
                match reg.get(&run_id) {
                    Some(r) => (r.status.clone(), r.started_at, Some(r.agent_id.clone())),
                    None => ("unknown".to_string(), 0i64, None),
                }
            };
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            let elapsed_sec = if started_at > 0 {
                ((now_ms - started_at) / 1000).max(0)
            } else {
                0
            };
            let budget_sec = crate::agent::engine::runtime::run_wall_clock_limit().as_secs();
            let mut step = 0usize;
            let mut total = 0usize;
            let mut title = String::new();
            let mut last_tool = String::new();
            let trace = events::get_trace(&run_id);
            if let Some(evts) = trace.get("events").and_then(|v| v.as_array()) {
                for ev in evts {
                    let p = ev.get("payload");
                    let t = p
                        .and_then(|p| p.get("type"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    match t {
                        "step_started" | "step_finished" | "step_retrying" | "step_blocked" => {
                            if let Some(plan) = p.and_then(|p| p.get("plan")) {
                                if let (Some(s), Some(t2)) = (
                                    plan.get("step").and_then(|v| v.as_u64()),
                                    plan.get("total").and_then(|v| v.as_u64()),
                                ) {
                                    step = s as usize;
                                    total = t2 as usize;
                                    title = plan
                                        .get("title")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("")
                                        .to_string();
                                }
                            }
                        }
                        "tool_started" => {
                            if let Some(name) = last_tool_of(p) {
                                last_tool = name;
                            }
                        }
                        _ => {}
                    }
                }
            }
            json!({
                "run_id": run_id,
                "status": status,
                "agentId": agent_id,
                "elapsedSec": elapsed_sec,
                "budgetSec": budget_sec,
                "step": step,
                "totalSteps": total,
                "stepTitle": title,
                "lastTool": last_tool,
            })
        }
        "agent_sweep_orphan_rounds" => {
            // L2 pillar①（2026-09-23）：孤儿轮次按需清扫——此前仅 App 启动时触发（round_compactor），
            // 外部自测无法在并发/取消后即时断言「无孤儿」。本工具补按需入口，返回本轮清扫的轮次数。
            match crate::agent::engine::round_compactor::sweep_orphan_rounds(app).await {
                Ok(n) => json!({ "ok": true, "swept": n }),
                Err(e) => json!({ "ok": false, "error": e }),
            }
        }
        // —— D' 产物回滚（2026-09-24）：工作空间快照列举 / 回滚（run 前由 pipeline 自动快照）——
        "agent_snapshot_list" => {
            let agent_id = args.get("agentId").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if agent_id.is_empty() {
                return json!({ "ok": false, "error": "缺少 agentId" });
            }
            match crate::ws_snapshot::list_snapshots(app, &agent_id) {
                Ok(list) => json!({ "ok": true, "count": list.len(), "snapshots": list }),
                Err(e) => json!({ "ok": false, "error": e }),
            }
        }
        "agent_snapshot_rollback" => {
            let agent_id = args.get("agentId").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let stamp = args.get("stamp").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let ws = args.get("workspace").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if agent_id.is_empty() || stamp.is_empty() || ws.is_empty() {
                return json!({ "ok": false, "error": "缺少 agentId / stamp / workspace" });
            }
            match crate::ws_snapshot::rollback_workspace(app, &agent_id, Path::new(&ws), &stamp) {
                Ok(msg) => json!({ "ok": true, "message": msg }),
                Err(e) => json!({ "ok": false, "error": e }),
            }
        }
        // —— 模块发现层（Rust 直读 workduo.db，零业务副作用）——
        "agent_list_models" => {
            fetch_rows(
                app,
                "SELECT id, name, model_name, provider, category, enabled, tool_calls, description, config FROM models ORDER BY created_at DESC",
                &[],
            )
            .await
        }
        "agent_list_skills" => {
            fetch_rows(
                app,
                "SELECT id, identifier, name, description, scenario, status, tags FROM skill_info ORDER BY created_at DESC",
                &[],
            )
            .await
        }
        "agent_list_mcps" => {
            fetch_rows(
                app,
                "SELECT id, alias_name, mcp_name, protocol_type, status, is_active, scenario, description FROM mcp_info ORDER BY created_at DESC",
                &[],
            )
            .await
        }
        "agent_list_mcp_tools" => {
            let mcp_id = args
                .get("mcp_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            fetch_rows(
                app,
                "SELECT id, mcp_id, tool_code, display_name, description, is_active FROM mcp_tool_definition WHERE mcp_id = ? ORDER BY created_at DESC",
                &[mcp_id],
            )
            .await
        }
        "agent_list_plugins" => {
            fetch_rows(
                app,
                "SELECT id, name, identifier, description, runtime, enabled, scenario FROM user_plugin_tool ORDER BY created_at DESC",
                &[],
            )
            .await
        }
        "agent_list_kbs" => {
            fetch_rows(
                app,
                "SELECT id, identifier, name, description, scenario, file_count FROM knowledge_base ORDER BY created_at DESC",
                &[],
            )
            .await
        }
        "agent_list_scenarios" => {
            let scope = args
                .get("scope")
                .and_then(|v| v.as_str())
                .unwrap_or("AGENT")
                .to_string();
            fetch_rows(
                app,
                "SELECT id, scope, value, label FROM scenario_category WHERE scope = ? ORDER BY created_at ASC",
                &[scope],
            )
            .await
        }
        // —— UI 意图层：派发到前端真实 handler ——
        "agent_ui_create" | "agent_ui_update" => {
            let intent = if name == "agent_ui_create" { "agent:ui_create" } else { "agent:ui_update" };
            // 解包 args.payload（MCP 工具入参形如 {payload: <AgentUpsertInput>}），避免双重嵌套。
            let p = args.get("payload").cloned().unwrap_or_else(|| args.clone());
            dispatch_ui(app, intent, p).await
        }
        "agent_ui_delete" => {
            let id = args.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            dispatch_ui(app, "agent:ui_delete", json!({ "id": id })).await
        }
        "agent_ui_get" => {
            let id = args.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            dispatch_ui(app, "agent:ui_get", json!({ "id": id })).await
        }
        "agent_ui_list" => dispatch_ui(app, "agent:ui_list", Value::Null).await,
        // —— 会话 / 轮次：经前端真实 handler（createSession / appendRound / updateRound / updateSession / list*）——
        "agent_session_create" | "agent_round_create" | "agent_round_update" | "agent_session_update" => {
            let intent = match name {
                "agent_session_create" => "agent:session_create",
                "agent_round_create" => "agent:round_create",
                "agent_round_update" => "agent:round_update",
                _ => "agent:session_update",
            };
            let p = args.get("payload").cloned().unwrap_or_else(|| args.clone());
            dispatch_ui(app, intent, p).await
        }
        "agent_session_list" => {
            let id = args.get("agentIdentifier").and_then(|v| v.as_str()).unwrap_or("").to_string();
            dispatch_ui(app, "agent:session_list", json!({ "agentIdentifier": id })).await
        }
        // —— 工程模块：绑定工程是 sessions 文件轨（.wd_mem/sessions 摘要落盘）的前提 ——
        "agent_project_ensure" => {
            let root = args.get("rootPath").and_then(|v| v.as_str()).unwrap_or("").to_string();
            dispatch_ui(app, "agent:project_ensure", json!({ "rootPath": root })).await
        }
        "agent_project_list" => dispatch_ui(app, "agent:project_list", Value::Null).await,
        "agent_session_get" => {
            let id = args.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            dispatch_ui(app, "agent:session_get", json!({ "id": id })).await
        }
        "agent_round_list" => {
            let sid = args.get("sessionId").and_then(|v| v.as_str()).unwrap_or("").to_string();
            dispatch_ui(app, "agent:round_list", json!({ "sessionId": sid })).await
        }
        // —— 插件模块（百宝箱 → 插件）：UI 级真实 handler（增删改查/启用/试跑/提取头注/执行日志）——
        "plugin_list" => dispatch_ui(app, "plugin:list", args.clone()).await,
        "plugin_get" => dispatch_ui(app, "plugin:get", args.clone()).await,
        "plugin_upsert" => dispatch_ui(app, "plugin:upsert", args.clone()).await,
        "plugin_delete" => dispatch_ui(app, "plugin:delete", args.clone()).await,
        "plugin_set_enabled" => dispatch_ui(app, "plugin:set_enabled", args.clone()).await,
        // 超时改走 `ui_intent_timeout` 分级（plugin:test = 180s），避免与表内定义两处不一致
        "plugin_test" => dispatch_ui(app, "plugin:test", args.clone()).await,
        "plugin_extract_meta" => dispatch_ui(app, "plugin:extract_meta", args.clone()).await,
        "plugin_list_run_logs" => dispatch_ui(app, "plugin:list_run_logs", args.clone()).await,
        // —— 知识库模块：UI 级真实 handler（创建/编辑/删除/列资产/新增文件/导入/建文件夹/移除/重建索引）——
        "kb_list" => dispatch_ui(app, "kb:list", args.clone()).await,
        "kb_get" => dispatch_ui(app, "kb:get", args.clone()).await,
        "kb_create" => dispatch_ui(app, "kb:create", args.clone()).await,
        "kb_update" => dispatch_ui(app, "kb:update", args.clone()).await,
        "kb_delete" => dispatch_ui(app, "kb:delete", args.clone()).await,
        "kb_list_assets" => dispatch_ui(app, "kb:list_assets", args.clone()).await,
        "kb_add_file" => dispatch_ui(app, "kb:add_file", args.clone()).await,
        "kb_import_file" => dispatch_ui(app, "kb:import_file", args.clone()).await,
        "kb_create_folder" => dispatch_ui(app, "kb:create_folder", args.clone()).await,
        "kb_remove_file" => dispatch_ui(app, "kb:remove_file", args.clone()).await,
        "kb_rebuild_index" => dispatch_ui(app, "kb:rebuild_index", args.clone()).await,
        "kb_add_tag" => dispatch_ui(app, "kb:add_tag", args.clone()).await,
        "kb_remove_tag" => dispatch_ui(app, "kb:remove_tag", args.clone()).await,
        "kb_rename_tag" => dispatch_ui(app, "kb:rename_tag", args.clone()).await,
        "kb_get_tags" => dispatch_ui(app, "kb:get_tags", args.clone()).await,
        // —— 记忆宫殿模块（设置 → 记忆宫殿）：UI 级 invoke 调用（与 MemoryPalace.tsx 同款）——
        "memory_list" => dispatch_ui(app, "memory:list", args.clone()).await,
        "memory_heatmap" => dispatch_ui(app, "memory:heatmap", args.clone()).await,
        "memory_anchor" => dispatch_ui(app, "memory:anchor", args.clone()).await,
        "memory_update" => dispatch_ui(app, "memory:update", args.clone()).await,
        "memory_delete" => dispatch_ui(app, "memory:delete", args.clone()).await,
        "memory_recall" => dispatch_ui(app, "memory:recall", args.clone()).await,
        "memory_list_candidates" => dispatch_ui(app, "memory:list_candidates", args.clone()).await,
        "memory_confirm_candidate" => dispatch_ui(app, "memory:confirm_candidate", args.clone()).await,
        "memory_reject_candidate" => dispatch_ui(app, "memory:reject_candidate", args.clone()).await,
        // —— 技能模块（设置 → 技能中心 / skill-hub）：UI 级真实 handler（增删改/启停/文件/导入导出）——
        // 无入参：枚举全部技能。此前本模块缺列表入口，外部客户端无法发现已有技能
        // （只能靠已知 id 调 skill_get）——与本工具链其余模块（agent/plugin/kb/memory 均有 *_list）对齐。
        "skill_list" => dispatch_ui(app, "skill:list", Value::Null).await,
        "skill_get" => dispatch_ui(app, "skill:get", args.clone()).await,
        "skill_upsert" => dispatch_ui(app, "skill:upsert", args.clone()).await,
        "skill_delete" => dispatch_ui(app, "skill:delete", args.clone()).await,
        "skill_set_status" => dispatch_ui(app, "skill:set_status", args.clone()).await,
        "skill_list_files" => dispatch_ui(app, "skill:list_files", args.clone()).await,
        "skill_read_file" => dispatch_ui(app, "skill:read_file", args.clone()).await,
        "skill_write_file" => dispatch_ui(app, "skill:write_file", args.clone()).await,
        "skill_export" => dispatch_ui(app, "skill:export", args.clone()).await,
        "skill_import" => dispatch_ui(app, "skill:import", args.clone()).await,
        // ---------------- 服务器托管层（Rust 直调 host::commands，Rust 直写 agent_server_ref） ----------------
        "server_host_list" => match crate::host::commands::server_host_list(app.clone()).await {
            Ok(list) => json!(list),
            Err(e) => json!({ "error": e }),
        },
        "server_host_get" => {
            let id = args.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            match crate::host::commands::server_host_get(app.clone(), id).await {
                Ok(Some(dto)) => json!(dto),
                Ok(None) => json!({ "error": "服务器不存在" }),
                Err(e) => json!({ "error": e }),
            }
        }
        "server_host_save" => {
            // 凭证红线（2026-09-25 加固）：MCP 通道不接收凭证明文——录入/改密只能在
            // App「百宝箱 → 服务器」UI 进行，防止明文经外部 Agent 会话记录泄露。
            // 编辑服务器时省略 secret = 保留原凭证（该语义不变，仅 UI 可写凭证）。
            for k in ["secret", "keyPassphrase"] {
                if args.get(k).and_then(|v| v.as_str()).map(|s| !s.is_empty()).unwrap_or(false) {
                    return json!({
                        "error": format!(
                            "MCP 通道不接收凭证明文（{k}）：录入或修改密码/私钥请在 App「百宝箱 → 服务器」UI 中进行；编辑时省略 secret 即保留原凭证。"
                        )
                    });
                }
            }
            let input: crate::host::commands::ServerHostInput = match serde_json::from_value(args.clone()) {
                Ok(i) => i,
                Err(e) => return json!({ "error": format!("参数错误: {e}") }),
            };
            match crate::host::commands::server_host_save(app.clone(), input).await {
                Ok(dto) => json!(dto),
                Err(e) => json!({ "error": e }),
            }
        }
        "server_host_delete" => {
            let id = args.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            match crate::host::commands::server_host_delete(app.clone(), id).await {
                Ok(()) => json!({ "ok": true }),
                Err(e) => json!({ "error": e }),
            }
        }
        "server_host_test_connection" => {
            // 凭证红线（2026-09-25 加固）：MCP 通道不接收凭证明文——录入/改密只能在
            // App「百宝箱 → 服务器」UI 进行，防止明文经外部 Agent 会话记录泄露。
            // 编辑服务器时省略 secret = 保留原凭证（该语义不变，仅 UI 可写凭证）。
            for k in ["secret", "keyPassphrase"] {
                if args.get(k).and_then(|v| v.as_str()).map(|s| !s.is_empty()).unwrap_or(false) {
                    return json!({
                        "error": format!(
                            "MCP 通道不接收凭证明文（{k}）：录入或修改密码/私钥请在 App「百宝箱 → 服务器」UI 中进行；编辑时省略 secret 即保留原凭证。"
                        )
                    });
                }
            }
            let input: crate::host::commands::ServerHostInput = match serde_json::from_value(args.clone()) {
                Ok(i) => i,
                Err(e) => return json!({ "error": format!("参数错误: {e}") }),
            };
            match crate::host::commands::server_host_test_connection(app.clone(), input).await {
                Ok(r) => json!(r),
                Err(e) => json!({ "error": e }),
            }
        }
        "agent_server_bind" => {
            let agent_id = args.get("agentId").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let server_ids: Vec<String> = args
                .get("serverIds")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                .unwrap_or_default();
            match crate::host::commands::agent_server_bind(app.clone(), agent_id, server_ids).await {
                Ok(r) => json!(r),
                Err(e) => json!({ "error": e }),
            }
        }
        /* ------------- S3 批次3（§8）：小分队（Squad）工具族 ------------- */
        "squad_list" => {
            fetch_rows(
                app,
                "SELECT s.id, s.name, s.mode, s.description, s.unique_id, s.leader_agent_id, s.updated_at, \
                 (SELECT COUNT(*) FROM agent_squad_member m WHERE m.squad_id = s.id) AS member_count \
                 FROM agent_squad s ORDER BY s.updated_at DESC",
                &[],
            )
            .await
        }
        "squad_get" => {
            let key = args.get("squadId").and_then(|v| v.as_str()).unwrap_or("").trim();
            if key.is_empty() {
                return json!({ "error": "缺少 squadId（内部 id 或 unique_id）" });
            }
            let squads = fetch_rows(
                app,
                "SELECT id, name, mode, description, unique_id, leader_agent_id, global_mcp_ids, workspace_dir, run_strategy FROM agent_squad WHERE id = ?1 OR unique_id = ?1",
                &[key.to_string()],
            )
            .await;
            // fetch_rows 返回 {rows:[…], count} 包装——必须先剥 rows 再取首行
            //（2026-09-30 修复：原 .as_array() 落在顶层对象上恒 None，squad_get 对正常 id 也报 not found）
            let squad_row = squads
                .get("rows")
                .and_then(|r| r.as_array())
                .and_then(|a| a.first())
                .cloned();
            match squad_row {
                Some(squad) => {
                    let sid = squad.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let members_resp = fetch_rows(
                        app,
                        "SELECT agent_id, role, persona_override, pipeline_order, depends_on, tool_profile_json, is_leader FROM agent_squad_member WHERE squad_id = ? ORDER BY CASE WHEN pipeline_order IS NULL THEN 0 ELSE 1 END, pipeline_order",
                        &[sid],
                    )
                    .await;
                    let members = members_resp
                        .get("rows")
                        .cloned()
                        .unwrap_or(Value::Array(Vec::new()));
                    json!({ "squad": squad, "members": members })
                }
                None => json!({ "error": "squad not found" }),
            }
        }
        "squad_run" => {
            let key = args.get("squadId").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            if key.is_empty() {
                return json!({ "error": "缺少 squadId（内部 id 或 unique_id）" });
            }
            let wait = args.get("wait").and_then(|v| v.as_bool()).unwrap_or(true);
            let prompt = args
                .get("prompt")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let contract_tasks: Option<Vec<SquadContractTask>> = args
                .get("contract")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|t| serde_json::from_value::<SquadContractTask>(t.clone()).ok())
                        .collect::<Vec<SquadContractTask>>()
                })
                .filter(|c| !c.is_empty());
            match crate::agent::squad::config::load_squad(app, &key).await {
                Ok(cfg) => {
                    let prompt = prompt.or(cfg.run_strategy.schedule_prompt.clone()).unwrap_or_default();
                    if wait {
                        // F013：MCP 触发无人值守——装配 run 级墙钟（wait 阻塞也由此有界）。
                        let session_id = run_squad_task(app, cfg, prompt, contract_tasks, None, true).await;
                        json!({ "ok": true, "sessionId": session_id, "waited": true })
                    } else {
                        let session_id = format!(
                            "sqs_{}_{}",
                            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0),
                            crate::agent::squad::squad_orchestrator::next_session_seq()
                        );
                        let app2 = app.clone();
                        let sid2 = session_id.clone();
                        tauri::async_runtime::spawn(async move {
                            // F013：MCP 异步触发无人值守——装配 run 级墙钟看门狗。
                            run_squad_task(&app2, cfg, prompt, contract_tasks, Some(sid2), true).await;
                        });
                        json!({ "ok": true, "sessionId": session_id, "waited": false })
                    }
                }
                Err(e) => json!({ "error": e }),
            }
        }
        "squad_get_session" => {
            match resolve_mcp_session_id(app, args).await {
                Some(sid) => fetch_rows(
                    app,
                    "SELECT id, squad_id, title, mode, status, snapshot, board_json, contract_json, pack_json, created_at, updated_at FROM agent_squad_session WHERE id = ?",
                    &[sid],
                )
                .await,
                None => json!({ "error": "缺少 sessionId（或带 squadId 以取最新会话）" }),
            }
        }
        "squad_list_rounds" => {
            match resolve_mcp_session_id(app, args).await {
                Some(sid) => {
                    let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(200);
                    let sql = format!(
                        "SELECT id, speaker_agent_id, role, kind, content, created_at FROM agent_squad_round WHERE session_id = ? ORDER BY created_at ASC LIMIT {limit}"
                    );
                    fetch_rows(app, &sql, &[sid]).await
                }
                None => json!({ "error": "缺少 sessionId（或带 squadId 以取最新会话）" }),
            }
        }
        "squad_submit_decision" => {
            let gate = args.get("gate").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            let raw_decision = args.get("decision").cloned().unwrap_or(Value::Null);
            let decision = match &raw_decision {
                Value::Bool(b) => if *b { "approve".to_string() } else { "reject".to_string() },
                Value::String(s) => s.trim().to_string(),
                _ => String::new(),
            };
            if gate.is_empty() || decision.is_empty() {
                return json!({ "error": "缺少 gate / decision" });
            }
            match resolve_mcp_session_id(app, args).await {
                Some(sid) => {
                    use crate::agent::squad::squad_orchestrator as orch;
                    let hit = match gate.as_str() {
                        "plan" => orch::resolve_plan_gate(&sid, decision == "approve"),
                        "checkpoint" => orch::resolve_squad_checkpoint(&sid, &decision),
                        "delivery" => orch::resolve_squad_delivery(&sid, decision == "approve"),
                        other => return json!({ "error": format!("未知 gate：{other}（plan|checkpoint|delivery）") }),
                    };
                    json!({ "ok": true, "sessionId": sid, "gate": gate, "resolved": hit })
                }
                None => json!({ "error": "缺少 sessionId（或带 squadId 以取最新会话）" }),
            }
        }
        "squad_cancel" => {
            let key = args.get("squadId").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            if key.is_empty() {
                return json!({ "error": "缺少 squadId" });
            }
            let n = crate::agent::squad::squad_orchestrator::cancel_squad_sessions(&key);
            json!({ "ok": true, "cancelled_sessions": n })
        }
        "squad_pause" => {
            let key = args.get("squadId").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            if key.is_empty() {
                return json!({ "error": "缺少 squadId" });
            }
            let n = crate::agent::squad::squad_orchestrator::squad_pause_sessions(&key);
            json!({ "ok": true, "paused_sessions": n })
        }
        "squad_resume" => {
            let key = args.get("squadId").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            if key.is_empty() {
                return json!({ "error": "缺少 squadId" });
            }
            let explicit = args
                .get("sessionId")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            match explicit {
                // 带 sessionId → 跨进程重入（从 BoardState + Contract 恢复，crash 恢复路径）。
                Some(sid) => {
                    match crate::agent::squad::squad_orchestrator::resume_squad_session(app, &key, &sid).await {
                        Ok(r) => json!({ "ok": true, "resumed": "reenter", "sessionId": r }),
                        Err(e) => json!({ "error": e }),
                    }
                }
                // 缺省 → 同进程清暂停标志（挂起中的波次/轮次继续）。
                None => {
                    let n = crate::agent::squad::squad_orchestrator::squad_resume_sessions(&key);
                    json!({ "ok": true, "resumed": "unpark", "resumed_sessions": n })
                }
            }
        }
        "squad_talk_to_task" | "squad_inject_to_task" => {
            let mode = if name == "squad_talk_to_task" {
                "pre_talk".to_string()
            } else {
                args.get("mode").and_then(|v| v.as_str()).unwrap_or("soft").to_string()
            };
            let content = args.get("content").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            let task_id = args.get("taskId").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            if content.is_empty() || task_id.is_empty() {
                return json!({ "error": "缺少 taskId / content" });
            }
            match resolve_mcp_session_id(app, args).await {
                Some(sid) => {
                    let squad_id = args
                        .get("squadId")
                        .and_then(|v| v.as_str())
                        .map(|s| s.trim().to_string())
                        .unwrap_or_default();
                    let pool = match get_pool(app).await {
                        Ok(p) => p,
                        Err(e) => return json!({ "error": e }),
                    };
                    // squadId 缺省时从会话反查。
                    let squad_id = if squad_id.is_empty() {
                        match sqlx::query_scalar::<_, String>(
                            "SELECT squad_id FROM agent_squad_session WHERE id = ?",
                        )
                        .bind(&sid)
                        .fetch_optional(&pool)
                        .await
                        {
                            Ok(Some(s)) => s,
                            _ => return json!({ "error": "sessionId 不存在" }),
                        }
                    } else {
                        squad_id
                    };
                    match crate::agent::squad::squad_orchestrator::squad_inject_send(
                        app, &pool, &squad_id, &sid, &task_id, &content, &mode,
                    )
                    .await
                    {
                        Ok(inject_id) => json!({ "ok": true, "injectId": inject_id, "sessionId": sid, "mode": mode }),
                        Err(e) => json!({ "error": e }),
                    }
                }
                None => json!({ "error": "缺少 sessionId（或带 squadId 以取最新会话）" }),
            }
        }
        "squad_broadcast_note" => {
            let note = args.get("note").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            if note.is_empty() {
                return json!({ "error": "缺少 note" });
            }
            match resolve_mcp_session_id(app, args).await {
                Some(sid) => {
                    let pool = match get_pool(app).await {
                        Ok(p) => p,
                        Err(e) => return json!({ "error": e }),
                    };
                    let squad_id = match sqlx::query_scalar::<_, String>(
                        "SELECT squad_id FROM agent_squad_session WHERE id = ?",
                    )
                    .bind(&sid)
                    .fetch_optional(&pool)
                    .await
                    {
                        Ok(Some(s)) => s,
                        _ => return json!({ "error": "sessionId 不存在" }),
                    };
                    match crate::agent::squad::squad_orchestrator::squad_broadcast_note(app, &pool, &squad_id, &sid, &note).await {
                        Ok(_) => json!({ "ok": true, "sessionId": sid }),
                        Err(e) => json!({ "error": e }),
                    }
                }
                None => json!({ "error": "缺少 sessionId（或带 squadId 以取最新会话）" }),
            }
        }
        "squad_export_pack" => {
            match resolve_mcp_session_id(app, args).await {
                Some(sid) => {
                    match crate::agent::squad::squad_orchestrator::squad_export_pack(app, &sid).await {
                        Ok(v) => v,
                        Err(e) => json!({ "error": e }),
                    }
                }
                None => json!({ "error": "缺少 sessionId（或带 squadId 以取最新会话）" }),
            }
        }
        "squad_anchor_memory" => {
            let squad_id = args.get("squadId").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            let key = args.get("key").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            let content = args.get("content").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            if squad_id.is_empty() || key.is_empty() || content.is_empty() {
                return json!({ "error": "缺少 squadId / key / content" });
            }
            let input = commands::AnchorSquadMemoryInput {
                squad_id: squad_id.clone(),
                agent_id: args.get("agentId").and_then(|v| v.as_str()).map(String::from),
                session_id: args.get("sessionId").and_then(|v| v.as_str()).map(String::from),
                key,
                content,
                category: Some(
                    args.get("category")
                        .and_then(|v| v.as_str())
                        .unwrap_or("general")
                        .to_string(),
                ),
            };
            match commands::anchor_squad_memory(app.clone(), input).await {
                Ok(item) => json!(item),
                Err(e) => json!({ "error": e }),
            }
        }
        _ => json!({ "error": format!("unknown tool: {name}") }),
    }
}

/// 把 MCP 参数合并成 RunAgentTaskInput（补全可选字段默认值）。
/// 字段名须 camelCase（与 Rust RunAgentTaskInput 的 serde rename 一致）。
fn merge_input(args: &Value) -> Result<commands::RunAgentTaskInput, String> {
    let mut v = args.clone();
    if let Value::Object(ref mut map) = v {
        for key in [
            "workspace",
            "sessionId",
            "roundId",
            "attachments",
            "planOverride",
            "preCompleted",
            "initialContext",
            "expectedArtifacts",
            "disabledSkillIds",
            "disabledMcpIds",
            "disabledMcpToolIds",
            "enabledSkillIds",
            "enabledMcpIds",
            "disabledPluginIds",
            "enabledPluginIds",
        ] {
            map.entry(key).or_insert(Value::Null);
        }
    }
    serde_json::from_value(v).map_err(|e| e.to_string())
}

/// UI 意图超时分级表（筑基支柱② 工具契约）。
///
/// 背景：所有 UI 级工具都经 `dispatch_ui` 派发到前端真实 handler 并等待回传，
/// 原先**一刀切 60s**。但部分意图是重量级异步操作（向量化 / 索引重建 / 依赖安装），
/// 60s 会被**误杀**——MCP 侧已返回超时错误，前端操作却仍在跑，调用方与真实状态不一致。
///
/// 分级判据一律**基于实测**，不按「看起来重」拍脑袋（2026-09-23 修正）：
///
/// - **60s（默认）覆盖绝大多数**：实测 `kb:create` 54ms / `kb:add_file`(300 段·24083 字) **74ms** /
///   `kb:rebuild_index` **11ms**（异步 spawn，仅返回 `{started}`，进度走事件）/
///   `kb:get` 15ms / `kb:list_assets` 9ms；`kb_list`/`plugin_list`/`memory_list`/`agent_ui_list`
///   5~12ms。**KB 与 CRUD 全为毫秒级**——初版曾按「向量化/索引重建很重」的想当然放到 300s，
///   实测证明完全不需要。
/// - **放宽是双刃剑**：超时值 = 真挂死时的等待时长，盲目放大会拖长故障恢复。
///   只有确有证据会慢的意图才放宽。
/// - **180s 仅给沙箱冷启动 / 依赖安装**：`plugin:test` 有历史依据（micromamba 冷启动，
///   依赖安装单独可达 120s）；`plugin:upsert` 可能触发依赖安装，同档。
fn ui_intent_timeout(intent: &str) -> u64 {
    match intent {
        // 沙箱冷启动 / 依赖安装（有实测/历史依据会慢）
        "plugin:test" | "plugin:upsert" => 180,
        // 其余（KB / CRUD / skill / memory / agent）实测均为毫秒级
        _ => 60,
    }
}

/// 经 Tauri 事件派发 UI 意图，等待前端回传。超时按 `ui_intent_timeout` 分级。
async fn dispatch_ui(app: &AppHandle, intent: &str, payload: Value) -> Value {
    dispatch_ui_timeout(app, intent, payload, ui_intent_timeout(intent)).await
}

/// `dispatch_ui` 的可配置超时变体。
///
/// 背景：UI 意图工具经 `mcp:intent` 派发到前端真实 handler 并等待回传。
/// 多数操作（CRUD）在 60s 内完成；但 `plugin:test`（端到端沙箱试跑）在
/// 首次冷启动 / 依赖自愈场景下耗时更长（python 经 micromamba 启动、依赖安装
/// 单独 120s），固定 60s 会误判超时。故对这类长耗时意图放开超时上限。
async fn dispatch_ui_timeout(
    app: &AppHandle,
    intent: &str,
    payload: Value,
    timeout_secs: u64,
) -> Value {
    let req_id = next_req_id();
    let (tx, rx) = tokio::sync::oneshot::channel::<Value>();
    pending().lock().unwrap_or_else(|e| e.into_inner()).insert(req_id.clone(), tx);
    let _ = app.emit(
        "mcp:intent",
        json!({ "id": req_id, "intent": intent, "payload": payload }),
    );
    match tokio::time::timeout(Duration::from_secs(timeout_secs), rx).await {
        Ok(Ok(v)) => v,
        Ok(Err(_)) => json!({ "error": "前端回传通道已关闭（receiver dropped）" }),
        Err(_) => json!({ "error": format!("等待前端 handler 响应超时（{}s）", timeout_secs) }),
    }
}

/// 前端完成 UI 意图处理后回传结果（由 mcpBridge 通过 invoke 调用）。
#[tauri::command]
pub async fn mcp_resolve_result(id: String, ok: bool, data: Value) {
    if let Some(tx) = pending().lock().unwrap_or_else(|e| e.into_inner()).remove(&id) {
        let _ = tx.send(json!({ "ok": ok, "data": data }));
    }
}

/// 工具清单（MCP 名称用下划线，符合 `^[a-zA-Z0-9_-]+$`）。
fn tools_list() -> Value {
    Value::Array(vec![
        tool(
            "agent_run_task",
            "运行一个 Agent 任务，返回 run_id（复用 run_task_ex，含 run_registry 记录）。\n\
【入参契约】字段名必须 camelCase，与 Rust `RunAgentTaskInput(#[serde(rename_all=\"camelCase\")]` 一致：\
agentId(必填) / prompt(必填) / workspace(可选, 工作区路径) / sessionId(可选, 会话 id) / roundId(可选, 轮次 id) / \
attachments / planOverride / preCompleted / initialContext / disabledSkillIds / disabledMcpIds / disabledMcpToolIds / \
enabledSkillIds / enabledMcpIds / disabledPluginIds / enabledPluginIds / expectedArtifacts。\n\
【自由会话 vs 任务会话】不传 workspace/sessionId/roundId = 自由会话（无产物持久化，仅事件流+轨迹缓冲）；\
传入 workspace 且前端已建 sessionId+roundId = 任务会话（run_task 终态仅自动回填 raw_messages_json）。\n\
【必做-结果回填】任务会话在 wait_task 终态后，必须取 agent_get_run_trace 的 reply/thinking 经 agent_round_update 回填 \
assistantAnswer/thinkingContent——否则 agent_conversation_round 的正文列为空，UI 会话历史抽查不到本次问答（2026-09-20 实锤）。\n\
【注意】get_run_logs 只回 Rust tracing 日志（不含思考/轨迹/正文）；完整轨迹请用 agent_get_run_trace（事件流缓冲，含 thinking/reply/plan/steps）。",
            json!({
                "type": "object",
                "properties": {
                    "agentId": { "type": "string", "description": "目标 Agent id" },
                    "prompt": { "type": "string", "description": "任务提示词" },
                    "workspace": { "type": "string", "description": "工作区（可选）" },
                    "sessionId": { "type": "string", "description": "会话 id（任务会话必填）" },
                    "roundId": { "type": "string", "description": "轮次 id（任务会话必填）" },
                    "attachments": { "type": "array", "description": "多模态附件 {type,dataUrl,name}" },
                    "planOverride": { "type": "object", "description": "分支重跑：完整计划 DAG" },
                    "expectedArtifacts": { "type": "array", "items": { "type": "string" }, "description": "P2-2 期望产物清单（相对工作空间路径）——非空且绑定 workspace 时注入系统提示做收尾核对（文件名逐字一致、缺一不可）；修复「做了活但不落盘最终产物」" },
                    "preCompleted": { "type": "array", "description": "分支重跑：已完成 head 步骤 task_id" },
                    "initialContext": { "type": "string", "description": "分支重跑：head 步骤摘要" },
                    "disabledSkillIds": { "type": "array", "items": { "type": "string" } },
                    "disabledMcpIds": { "type": "array", "items": { "type": "string" } },
                    "disabledMcpToolIds": { "type": "array", "items": { "type": "string" } },
                    "enabledSkillIds": { "type": "array", "items": { "type": "string" } },
                    "enabledMcpIds": { "type": "array", "items": { "type": "string" } },
                    "disabledPluginIds": { "type": "array", "items": { "type": "string" } },
                    "enabledPluginIds": { "type": "array", "items": { "type": "string" } }
                },
                "required": ["agentId", "prompt"]
            }),
        ),
        tool(
            "agent_get_status",
            "查询 run_id 的当前状态（含审批/恢复挂起详情）。返回 AgentStatusDetail：status(running | **awaiting_decision** | succeeded | partial | blocked | failed | cancelled；台账未落上时退回 done|error|cancelled) / endedReason(done | completed_with_skips | user_cancel | orphaned | orphaned_awaiting | …) / error（partial 时的降级原因原文，点名是哪一步打折） / agentId / waitingApproval / recoveryWaiting / pending / source。**awaiting_decision 是活的半终态**：卡片正等人点头，既不是在干活也不是失败，别拿它当超时重发任务；它翻回 running 或进终态都用 agent_wait_for_state 等。App 被杀时若停在这个状态，重启后收割成 `blocked` + `endedReason='orphaned_awaiting'`（当时在等人点头），与干活中被杀的 `blocked` + `orphaned` 是两个值——续跑点不同。pending 三形态：{kind:'tool',request}（调 agent_submit_approval）、{kind:'plan',goal,stepCount}（调 agent_submit_plan_decision）、{kind:'recovery',request:{step,title,reason,summary,tier,…}}（调 agent_submit_recovery_decision）；kind 取值与台账挂起记账同一张词表（tool/plan/recovery/choice）。⚠️ `ask_user_choice` 那张卡不进 pending 明细（只活在工具上下文里），它挂起时你看不到 waitingApproval，靠 status=='awaiting_decision' 判断。source='memory' 表示读的是在跑任务的现场（挂起详情可用）；source='ledger' 表示这条 run 已不在内存注册表（App 重启过 / 别的进程跑的），此时**只报台账三样，pending 恒为 null**——查不到挂起不等于没有挂起。run_id 两边都查不到才报 run_id 不存在。**判成功要看 status=='succeeded' 且 endedReason=='done'**；`partial` 表示有步骤被跳过或没提交终态，不是成功。等状态变化请用 agent_wait_for_state，别轮询本工具。必填是 run_id（不是 agentId）。",
            json!({ "type": "object", "properties": { "run_id": { "type": "string" } }, "required": ["run_id"] }),
        ),
        tool(
            "agent_wait_task",
            "轮询等待 run_id 进入终态；但若任务卡在人工审批，立即带 interrupted=true 返回（而非空转超时），让外部 Agent 去提交审批决策。传 timeout_ms 控制上限。终态词汇与 agent_get_status 同源（`succeeded`|`partial`|`blocked`|`failed`|`cancelled`，台账未落上时退回 `done`|`error`）——**`partial` 也是终态**，别等它变成 done。返回体同 AgentStatusDetail（含 endedReason/error/source）。",
            json!({ "type": "object", "properties": { "run_id": { "type": "string" }, "timeout_ms": { "type": "number" } }, "required": ["run_id"] }),
        ),
        tool(
            "agent_wait_for_state",
            "阻塞等待 run_id 的**状态签名变化**（闸换了没有、换成哪一道）、进入终态，或超时。返回 `{changed, reason(terminal|state_changed|timeout|gone), elapsed_ms, before, after, detail}`，detail 就是 agent_get_status 的完整返回体（含 pending.kind / approvalId / tier）。用途：驱动长任务时用它取代轮询 agent_get_status——审批门禁、计划门禁、恢复门禁之间的每一次切换都会立刻拿到，不用自己每 20 秒解析一遍。读的是与 agent_get_status 同一个函数，不引入第二套状态源；run 已不在内存注册表时回读台账（detail.source='ledger'）。内存与台账都查不到才按 reason=gone 返回而不是报错。",
            json!({ "type": "object", "properties": {
                "run_id": { "type": "string" },
                "timeout_ms": { "type": "number", "description": "默认 180000（3 分钟）。要等过审批 300s + 恢复 900s 整条链就传 1500000" }
            }, "required": ["run_id"] }),
        ),
        tool(
            "agent_submit_approval",
            "回传高危工具审批决策（对应前端审批弹窗，同源语义）。将 tasks 从审批挂起中唤醒。",
            json!({ "type": "object", "properties": {
                "agentId": { "type": "string", "description": "目标 Agent id（多任务并行时必填，路由到对应挂起审批；省略则取唯一在跑任务）" },
                "approvalId": { "type": "string", "description": "审批 id（来自 agent_get_status 返回的 pending.request.approvalId）" },
                "decision": { "type": "string", "enum": ["approve", "skip", "takeover"], "description": "approve=授权执行 / skip=跳过本次调用 / takeover=授权+注入补充指示" },
                "guidance": { "type": "string", "description": "takeover 时的补充指示（可空，空等价于 approve）" },
                "remember": { "type": "boolean", "description": "**仅 host 域有效**：记住该服务器授权（本任务内同操作不再询问），默认 false。本地工具审批已无记住机制（M1-3③ 第4步撤销：过去的键是信号粒度、不含参数，批准一次等于放过整类操作），本地卡的 grantKey 恒为 null，传 remember 不产生任何效果。" },
                "grantKey": { "type": "string", "description": "策略授权 key（与 pending.request.grantKey 配对；remember=true 时必带）" }
            }, "required": ["approvalId", "decision"] }),
        ),
        tool(
            "agent_submit_plan_decision",
            "回传计划审批门禁决策（对应前端「计划确认」弹窗，同源语义）。复合任务规划完成后、执行前挂起等待。",
            json!({ "type": "object", "properties": {
                "agentId": { "type": "string", "description": "目标 Agent id（多任务并行时必填；省略则取唯一在跑任务）" },
                "decision": { "type": "string", "enum": ["approve", "reject", "revise"], "description": "approve=按原计划执行 / reject=整体放弃 / revise=回灌修改意见重新规划" },
                "guidance": { "type": "string", "description": "revise 时的修改意见（可空，空等价于 approve）" }
            }, "required": ["decision"] }),
        ),
        tool(
            "agent_submit_recovery_decision",
            "回传步骤级恢复决策（对应前端「恢复面板」，同源语义）。子任务失败且自动重试耗尽后挂起等待：get_status 出现 pending.kind='recovery'（recoveryWaiting=true）时调用本工具放行，否则 run 永久卡在恢复门禁。",
            json!({ "type": "object", "properties": {
                "agentId": { "type": "string", "description": "目标 Agent id（多任务并行时必填；省略则取唯一在跑任务）" },
                "decision": { "type": "string", "enum": ["retry", "skip", "takeover", "change-approach"], "description": "retry=重跑该步 / skip=标记跳过并继续后续步骤 / takeover=携带补充指示引导式重试 / change-approach=回灌新方案重规划" },
                "guidance": { "type": "string", "description": "takeover / change-approach 时的补充指示（可空，空等价于各自默认回灌诊断重试）" }
            }, "required": ["decision"] }),
        ),
        tool(
            "agent_cancel_task",
            "取消指定 Agent 的当前任务（best-effort：置位取消标志并唤醒审批/计划/恢复挂起，后台流水线尽快终止）。
取消不可回退：已经执行掉的工具副作用（写文件、跑命令）不会撤销，本轮已推流的正文保留；台账记 status=cancelled / ended_reason=user_cancel，且**不进降级清单**——与 agent_submit_approval 的 decision=skip（那一步被跳过，整轮落 partial）是两回事。",
            json!({ "type": "object", "properties": {
                "agentId": { "type": "string", "description": "目标 Agent id（多任务并行时必填；省略则取唯一在跑任务）" }
            } }),
        ),
        tool(
            "agent_submit_guidance",
            "【运行中追加引导】往一条**正在跑**的单 Agent 运行里插一句话（T5-b）。用于跑到一半发现方向不对、要补一个约束、要提醒别看漏了某个文件——不必停下来重跑，也不必等它弹卡。\n\
语义（这是硬边界，不是实现细节）：\
- **排队到安全点**：这句话在下一个工具轮边界注入，**绝不打断当前正在执行的那一次工具调用**（拍板依据见方案附录 E.4 #2：打断在跑的工具会留下半截状态）。返回体里的 effective_at='next_tool_round' 就是这个意思。\n\
- **不需要有卡待决**：与 agent_submit_recovery_decision 的 takeover 是两回事——那条必须步骤正受阻，这条随时可发。\n\
- 单条 ≤2000 字、同一条运行两次间隔 ≥2 秒；超长按错误返回，不静默截断。无在跑任务、运行刚结束、内容为空也都报错（不是 Ok(false)）。\n\
- **每一句都有下落**：入队即落 agent_run_inject（status=queued），注入时翻 delivered；若运行在安全点之前就到终点，这句翻 dropped 且**不会投给下一次运行**。可查该表，或看 agent_get_run_trace 里的 agent-run-guidance 事件。\n\
- 生效对象是这条运行接下来的步骤，不回改已执行完的步骤产出。",
            json!({ "type": "object", "properties": {
                "agentId": { "type": "string", "description": "目标 Agent id（多任务并行时必填；省略则取唯一在跑任务）" },
                "content": { "type": "string", "description": "要补的那一句话（≤2000 字，会被原样作为用户补充指示注入）" }
            }, "required": ["content"] }),
        ),
        tool(
            "agent_check_resume",
            "【断点续跑·判定】问「这条中断的运行能不能接着跑、不能的话是因为什么」（T5-c）。只读，不启动任何东西。\n\
返回 {runId, resumable, blockedBy?, blockedDetail?, status, endedReason?, totalSteps, doneSteps, pendingTitles[], resumedBy?}。\n\
【blockedBy 词表（与 Rust commands::resume_block 同源，界面按它出文案、不要自己猜）】\n\
no_run 台账查不到 / no_agent 角色已删 / not_interrupted 那次是跑完的（succeeded|partial|failed 都没有断点）/\n\
still_active 那次还在跑或正等人点头 / no_session 没会话归属 / no_workspace 没绑工作目录 /\n\
no_graph 工作目录的实体图打不开 / no_plan 图里那份计划已不属于这次运行（P5：后来的任务会把它作废）/\n\
already_done 步骤全部闭环 / already_resumed 已经被别的运行接过（resumedBy 给那条的 run_id）。\n\
【续跑的射程，别当逐字恢复】接得住「哪一步做完、产出是什么」（已闭环步骤的结果当基底喂给后面），\n\
接不住「那一步里模型逐条说过什么」——逐条报文要重新看 agent_get_run_trace 的 agent-subtask-transcript 事件；\n\
正在等的那张审批卡也不会重现——卡片结构上是内存 oneshot（方案 E.1 P8），续跑是从步骤边界重新执行。",
            json!({ "type": "object", "properties": {
                "run_id": { "type": "string", "description": "要续的那次运行 id" }
            }, "required": ["run_id"] }),
        ),
        tool(
            "agent_resume",
            "【断点续跑·执行】接着一条被中断的运行往下跑（T5-c），返回**新的** run_id。\n\
与 squad_resume 对称：小分队早就有跨进程续跑，单 Agent 侧此前没有对应物（方案 E.1 P4——\n\
「接着跑」只对内存里还留着计划的前端成立，关页面即不可达）。\n\
【语义】\n\
- 算**新一次运行**：新 run_id，台账记 resumed_from 指向被续的那次（并到一行会把 token、耗时、\n\
  改动台账、快照全部串台，见方案附录 E.4 #1）。\n\
- 从**实体图**恢复计划与每步状态，不新增检查点列；已闭环的步骤跳过执行，其产出摘要作为基底。\n\
- 不再走一次 LLM 规划（plan_override 直接采用），也不允许任何路径把恢复源本身销毁（P5）。\n\
- 只接已断掉的运行（blocked / cancelled）：正在跑的不抢（E.3 明确不做跨进程接管在跑的运行）。\n\
- 续跑出来的新运行**不写进原会话正文**（round_id 不复用）：材料进运行档案，原那轮的转录保持封存可比对。\n\
【先判后跑】调用前用 agent_check_resume 拿原因；不可续时本工具直接返回那句原因，不开新运行。",
            json!({ "type": "object", "properties": {
                "run_id": { "type": "string", "description": "被中断的那次运行 id（blocked / cancelled）" }
            }, "required": ["run_id"] }),
        ),
        tool(
            "agent_get_run_logs",
            "增量读取 Rust 运行日志（workduo.log.YYYY-MM-DD），按游标/时间窗过滤。",
            json!({ "type": "object", "properties": {
                "cursor": { "type": "integer", "description": "字节/行游标，传上次返回的 next_cursor" },
                "since_ts": { "type": "string", "description": "起始时间戳字符串" },
                "level": { "type": "string", "description": "日志等级过滤（INFO/WARN/ERROR）" },
                "limit": { "type": "integer", "description": "最大返回行数" }
            } }),
        ),
        tool(
            "agent_get_run_trace",
            "自测闭环专用：取出指定 run 的完整执行轨迹（事件流缓冲）。\n\
返回体为 {\"run_id\":..., \"trace\":{events,thinking,reply,counts}} 包裹结构（取字段须先剥 trace 层，如 r.trace.reply）。\n\
与 agent_get_run_logs（仅 Rust tracing 日志）互补：本工具返回 events（plan/step/tool/intent/status/task_done 等结构化事件）、\
thinking（累计思考过程）、reply（累计正文回复）、counts（各维度计数）。\n\
用途：判断「整链哪里断」——例如 events 里有没有 plan_generated、step 卡在哪、thinking 是否出现、reply 是否为空。\n\
#8 per-run：必须传 run_id（由 run_task_ex 返回的 run_id），按 run 取独立桶，并发 run 互不串台；不传则取空桶。\
须在 wait_task 返回 done 后调用，且须用启动该 run 的同一 run_id。\n\
台账 D4：内存桶 miss（App 重启 / 超出 128 上限淘汰）时自动回退查落盘归档（agent_run_trace）——\
同一工具即可回放历史 run 的完整轨迹。",
            json!({ "type": "object", "properties": { "run_id": { "type": "string", "description": "run_task_ex 返回的运行 id；不传则返回空轨迹桶" } }, "required": ["run_id"] }),
        ),
        tool(
            "agent_get_run_history",
            "台账 D4：列出历史 run 的归档索引（agent_run_trace 落盘表）。\n\
按 session_id 或 agent_id 过滤（两者至少传一个），按 started_at 倒序，默认返回最近 20 条。\n\
每条含 run_id / started_at / finished_at / reply 首行摘要 / token 用量 / 事件数——\
用于「回放历史任务轨迹」时先选 run，再以 agent_get_run_trace 取完整时间线。",
            json!({ "type": "object", "properties": {
                "session_id": { "type": "string", "description": "按会话过滤（推荐，与 agent_session_create 返回的 id 对应）" },
                "agent_id": { "type": "string", "description": "按智能体过滤" },
                "limit": { "type": "integer", "description": "返回条数上限，默认 20，上限 100" }
            } }),
        ),
        tool(
            "agent_session_compact_status",
            "会话滚动压缩状态 + 成本观测（全量扩展轮补口）：返回 {totalTurns, summaryRoundCount, pendingUncompacted, triggerThreshold(5), willTriggerNext, summaryChars, tokens{prompt,completion,tools}, projectBound}。\n\
pendingUncompacted 达到 5 时后台压缩触发（滚动合并旧轮次进 summary）；projectBound=false 时 .wd_mem/sessions 文件轨不落盘（仅 DB 轨）。\n\
用途：上下文压缩测试的可观测口；agent_get_run_trace.counts 亦新增 prompt_tokens/completion_tokens。",
            json!({ "type": "object", "properties": { "sessionId": { "type": "string", "description": "会话 id（agent_session_create 返回）" } }, "required": ["sessionId"] }),
        ),
        tool(
            "agent_get_run_progress",
            "长任务进度观测（P2-1，2026-09-23）：外部驱动轮询这个而非干等。返回 {run_id, status, agentId, elapsedSec, budgetSec(默认 1800), step, totalSteps, stepTitle, lastTool}。\n\
status 用台账词汇：`running` | `succeeded` | `partial` | `blocked` | `failed` | `cancelled`（台账未落上时退回内存态 `done`|`error`；run 完全查不到时 `unknown`）——`partial` 表示有步骤被跳过或没提交终态，不是成功。\n\
step/totalSteps 来自规划事件（未规划或 SIMPLE_CHAT 为 0/0）；lastTool=最近一次工具调用名；elapsedSec 逼近 budgetSec 即将进入预算软窗口（最后 30s 停止发起新步骤、优雅收尾）。",
            json!({ "type": "object", "properties": { "run_id": { "type": "string", "description": "run_task_ex 返回的运行 id" } }, "required": ["run_id"] }),
        ),
        tool(
            "agent_sweep_orphan_rounds",
            "孤儿轮次按需清扫（2026-09-23）：并发/取消/崩溃可能遗留 end_time IS NULL 的「进行中」轮次（UI 永远显示进行中）。此前仅 App 启动时清扫，本工具补按需入口——返回 {ok, swept}（本次标记终态的轮次数）。\n用途：自测驱动在并发/取消后调用本工具，再核对无残留「进行中」轮次，断言「不残留孤儿」。
代价：只把 end_time IS NULL 的轮次标记成终态（改展示态与统计），不动问答正文与产物；标记后无法还原成「进行中」。",
            json!({ "type": "object", "properties": {} }),
        ),
        tool(
            "agent_snapshot_list",
            "工作空间快照列举（D' 产物回滚，2026-09-24）：每次 run_task 前引擎自动对工作空间业务文件做快照（排除 .wd_mem 等内部结构），每 agent 保留最近 5 份。返回 {ok, count, snapshots:[{stamp, path, files}]}。用途：任务产物写坏/需要回退时，先用本工具查可用快照，再调 agent_snapshot_rollback。",
            json!({ "type": "object", "properties": { "agentId": { "type": "string", "description": "智能体 id" } }, "required": ["agentId"] }),
        ),
        tool(
            "agent_snapshot_rollback",
            "工作空间回滚到指定快照（D' 产物回滚，2026-09-24）：清空工作空间业务文件并从快照恢复（.wd_mem 等内部结构保留）。回滚前引擎自动对当前状态再做一次安全快照（回滚可撤销）。配合 agent_snapshot_list 使用。\n⚠️ 会覆盖工作空间当前业务文件——先确认当前无未保存的有价值改动。",
            json!({ "type": "object", "properties": { "agentId": { "type": "string", "description": "智能体 id" }, "stamp": { "type": "string", "description": "快照时间戳（agent_snapshot_list 返回）" }, "workspace": { "type": "string", "description": "工作空间根目录绝对路径" } }, "required": ["agentId", "stamp", "workspace"] }),
        ),
        tool(
            "agent_ui_create",
            "经前端真实 handler 创建 Agent（完整 Tauri2 全流程：前端校验→mapper SQL→tauri-plugin-sql→SQLite）。\n\
【智能体装配指引】给定一句话需求（如『合同审计助手』），应先依次调用 agent_list_models / agent_list_mcps / agent_list_mcp_tools / agent_list_skills / agent_list_plugins / agent_list_kbs / agent_list_scenarios 拿到真实可选集，再智能判断后组装 payload。\n\
【payload = AgentUpsertInput 字段】\n\
- name(必填) 智能体名；identifier(必填, 须匹配 ^[a-zA-Z0-9_-]+$) 唯一标识；scenario 场景 value（来自 agent_list_scenarios 的 value）；description 描述；systemPrompt 人设与指令(markdown)；welcomeMessage 欢迎语。\n\
- llmId(必填) 大脑模型 id（来自 agent_list_models，category∈{text,multimodal} 且 enabled=1）；llmConfig 可选参数副本(JSON)；ttsId/sttId 可选（嘴巴/耳朵，category 分别为 tts/stt）。\n\
- mcpTools: 数组，元素 {mcpId, toolId}，toolId 来自 agent_list_mcp_tools（服务数 M2 起不限、工具总数≤10）。\n\
- skillIds: 技能 id 数组（数量 M2 起不限，来自 agent_list_skills；原先的 3 个上限已解除，见 agent_ui_create 末尾说明）。\n\
- pluginIds: 本地插件 id 数组（≤10，来自 agent_list_plugins）。\n\
- kbIds: 知识库 id 数组（无上限，来自 agent_list_kbs）。\n\
- projectIds: 授权工程 id 数组（M2，写 agent_project_ref；id 来自 agent_project_ensure / 工程列表）。\
**三态必须分清：缺省＝不动现有授权，空数组＝清空，非空＝只授权这几个工程**。\
它答的是「这个角色能进哪几个工程」，不是「这次在哪个工程跑」——后者由会话的 projectId 决定并记进 agent_run.project_id。\
授权清单**不做硬拦**（真边界是 workspace/PathGuard），越界时运行记录照实标注、对话页提示一句。\n\
- runMode: **决定要不要弹卡的唯一开关**，'plan_only'(只读规划，除只读外一律拒绝) | 'controlled'(受控执行，缺省/无法识别都落这档) | 'workspace_auto'(工作区自治) | 'full_access'(完全权限)。判据 = 运行模式 × 工具副作用档位（见 gate.rs decide），不是扫文本关键词。\n\
- isActive 默认 true；autoToolExecMode 默认 false；allowSandbox 默认 true；memoryMode 默认 'off'('off'|'active'|'forced')；planAutoApproveMode 默认 'always'，语义：'always'=每次计划都人工确认（最严格）/ 'sensitive'=仅含敏感操作的计划需确认 / 'never'=计划自动放行全自动执行（外部无人值守驱动推荐；高危工具审批与恢复门禁仍独立生效）。\n\
【选值启发-合同/文档审计类】大脑优先选 tool_calls=1 的强推理模型；MCP 选文件/文档类并挑 read/write/search/extract 工具；Skill 选文档分析/法律类；KB 绑定合同语料库；scenario 选 'office-efficiency' 或 'data-analysis'。\n\
【必做-步骤2模型参数副本】选中 llmId 后，必须取 agent_list_models 返回的对应行 config（JSON 字符串），解析为对象后原样写入 llmConfig；ttsId/sttId 同理写入 ttsConfig/sttConfig。漏写 llmConfig 等价于 UI 未展开参数卡，模型无参调用，属漏配。\n\
【必做-行为策略字段】isActive/runMode/allowSandbox/memoryMode/planAutoApproveMode 必须在 payload 中**显式赋值**，不要省略（省略会落到 upsertAgent 的兜底默认，可能与 UI 向导默认值不一致：UI 向导默认 allowSandbox=true，而 upsertAgent 默认 false）。外部无人值守驱动建议：isActive=true、runMode='workspace_auto'（工作区内的写与命令自己干，出网/远程仍要点头）或 'full_access'（全放行只留痕）、allowSandbox=true、memoryMode='off'、planAutoApproveMode='never'（否则每轮复合任务都会卡计划门禁等确认）。\n\
注意 `autoToolExecMode` 已无消费者（v44 起由 runMode 取代，schema 迁移已把旧布尔为 1 的角色回填成 workspace_auto），传它不产生任何效果；照旧只传 autoToolExecMode=true 装配出来的 Agent 仍落在默认档 controlled。\n\
【M2 两处口径变更】1) 技能数与 MCP 服务数的 3 个上限已解除：Rust 侧原先超出即**静默截断**（挂 5 个只用 3 个且无处可查），现按绑定关系全量装配；MCP 工具总数 ≤10 与插件 ≤10 不变。2) `llmConfig` 现在真的生效：它逐键覆盖 `models.config`（0 与 false 算显式设过），投递前按 OpenAI 线协议改名（maxTokens→max_tokens、topP→top_p、frequencyPenalty→frequency_penalty、presencePenalty→presence_penalty、stop 逗号串转数组），非请求字段（contextLength/visionDetail/supportedInputs/maxImages）不再发给网关。\n\
【必做-MCP 工具选择】凡 mcpTools 挂载了 MCP 服务，必须再经 agent_list_mcp_tools(mcp_id) 选出具体工具，以 {mcpId, toolId} 写入 mcpTools（工具≤10；服务数 M2 起不限），不能只挂服务不勾工具。",
            json!({ "type": "object", "properties": { "payload": { "type": "object", "description": "AgentUpsertInput 字段（装配规则见 description）" } }, "required": ["payload"] }),
        ),
        tool(
            "agent_ui_update",
            "经前端真实 handler 更新 Agent（同 upsertAgent 入口，payload 必须含已存在 Agent 的 id）。装配规则与 agent_ui_create 的 description 一致：先调用各 agent_list_* 工具取真实可选集，再组装 payload。",
            json!({ "type": "object", "properties": { "payload": { "type": "object", "description": "AgentUpsertInput 字段（须含 id）" } }, "required": ["payload"] }),
        ),
        tool(
            "agent_ui_delete",
            "经前端真实 handler 删除 Agent。
不可逆：删 agent_info 行并级联清 agent_mcp_ref / agent_skill_ref / agent_plugin_ref / agent_kb_ref 四类绑定；**不删**历史会话、轮次与运行台账（它们保留但成为无主记录）。只想临时停用请改 isActive=false。",
            json!({ "type": "object", "properties": { "id": { "type": "string" } }, "required": ["id"] }),
        ),
        tool(
            "agent_ui_get",
            "经前端真实 handler 查询单个 Agent。",
            json!({ "type": "object", "properties": { "id": { "type": "string" } }, "required": ["id"] }),
        ),
        tool(
            "agent_ui_list",
            "经前端真实 handler 列出全部 Agent（精简字段，供核对）。",
            json!({ "type": "object", "properties": {} }),
        ),
        // —— 会话 / 轮次：与 Agent 对话页「发送」同款真实链路（createSession→appendRound→run→updateRound）——
        tool(
            "agent_project_ensure",
            "确保工程档案存在（幂等，与工程页同款真实 handler）：按规范化 root_path 单例——命中复用，否则自动建档（默认取叶目录名）。\n\
返回工程记录（id/name/rootPath...）。\n\
用途：**创建会话前先建工程，再把 projectId 传给 agent_session_create**——绑定工程后，会话滚动压缩摘要才会落盘到 `.wd_mem/sessions/{id}.summary.md`（文件轨），否则仅存 DB 轨。",
            json!({ "type": "object", "properties": { "rootPath": { "type": "string", "description": "工程根目录的绝对路径" } }, "required": ["rootPath"] }),
        ),
        tool(
            "agent_project_list",
            "列出全部工程档案（id/name/rootPath/isPinned/isArchived/lastActiveAt）。",
            json!({ "type": "object", "properties": {} }),
        ),
        tool(
            "agent_session_create",
            "经前端真实 handler 创建智能体会话（与对话页「新建对话」同款）：createSession(agentIdentifier, sessionName?, {projectId?})。\n\
返回新建 session（含 id/sessionName/agentCode/status='RUNNING'/from_site='DEBUG_CHAT' 等）。\n\
用途：在跑任务前先建会话，使 run_task 带上 sessionId，跑完历史可经 UI 会话列表抽查。\n\
入参：payload={ agentIdentifier(必填, Agent 的 identifier), sessionName(可选), projectId(可选, 绑工程) }。",
            json!({ "type": "object", "properties": { "payload": { "type": "object", "description": "{agentIdentifier,sessionName?,projectId?}" } }, "required": ["payload"] }),
        ),
        tool(
            "agent_round_create",
            "经前端真实 handler 追加一轮（与对话页点「发送」时同款）：appendRound({sessionId, llmCode?, roundIndex, userQuestion, startTime?})。\n\
返回新建 round（含 id）。run_task 的 roundId 必须传此 id，后端才会在终态回填 agent_conversation_round 的 raw_messages_json，且本工具链再经 agent_round_update 回填 thinking_content/assistant_answer 供 UI 展示。\n\
入参：payload={ sessionId(必填), llmCode(可选, Agent 的 llmId), roundIndex(必填, 从0自增), userQuestion(可选, 本次提问文本), startTime(可选) }。",
            json!({ "type": "object", "properties": { "payload": { "type": "object", "description": "{sessionId,llmCode?,roundIndex,userQuestion?,startTime?}" } }, "required": ["payload"] }),
        ),
        tool(
            "agent_round_update",
            "经前端真实 handler 回填一轮结果（与对话页流式结束后同款）：updateRound(roundId, patch)。\n\
必做：run_task 完成后，把 agent_get_run_trace 取到的 reply/thinking 回填，使 UI 会话历史可见本次问答；否则 round 行 assistant_answer/thinking_content 为空，UI 抽查不到正文。\n\
入参：payload={ roundId(必填), patch(可选, 字段含 assistantAnswer/thinkingContent/toolCallsSummary/planStepsSummary/segments/inputTokens/outputTokens/endTime) }。",
            json!({ "type": "object", "properties": { "payload": { "type": "object", "description": "{roundId,patch?}" } }, "required": ["payload"] }),
        ),
        tool(
            "agent_session_update",
            "经前端真实 handler 更新会话状态（与对话页结束同款）：updateSession(id, patch)。\n\
用途：run_task 完成后把会话状态置为 'COMPLETED'（或出错置 'ERROR'）并写 endTime，UI 会话列表才显示「已完成」。\n\
入参：payload={ id(必填), patch(可选, 字段含 status/endTime/summary/errorMessage 等) }。",
            json!({ "type": "object", "properties": { "payload": { "type": "object", "description": "{id,patch?}" } }, "required": ["payload"] }),
        ),
        tool(
            "agent_session_list",
            "经前端真实 handler 列出某 Agent 的全部会话（按置顶+更新时间倒序）。",
            json!({ "type": "object", "properties": { "agentIdentifier": { "type": "string", "description": "Agent identifier" } }, "required": ["agentIdentifier"] }),
        ),
        tool(
            "agent_session_get",
            "经前端真实 handler 按 id 查询单个会话。",
            json!({ "type": "object", "properties": { "id": { "type": "string" } }, "required": ["id"] }),
        ),
        tool(
            "agent_round_list",
            "经前端真实 handler 列出某会话的全部轮次（按 round_index 升序）。",
            json!({ "type": "object", "properties": { "sessionId": { "type": "string" } }, "required": ["sessionId"] }),
        ),
        tool(
            "agent_list_models",
            "【模块发现】读取 workduo.db.models，列出全部可用模型。返回每行含 id/name/model_name/provider/category/enabled/tool_calls/description/config。\n用途：为 agent_ui_create 的 llmId/ttsId/sttId 选值。category∈{text,multimodal,tts,stt,embedding,rerank,image}；大脑(llmId)必须选 category∈{text,multimodal} 且 enabled=1 的模型；需工具调用的智能体优先选 tool_calls=1 的模型。category=image（图片生成）模型不作大脑：存在 enabled=1 的 image 模型时引擎自动注册 native__generate_image 工具，全体智能体经该工具生图（全局取最新启用的 image 模型）。\n⚠️ config 字段=该模型的「默认参数副本」（JSON 字符串，内容即其所属 category 对应的参数对象，如 multimodal 模型 config 为温度/TopP/maxTokens/visionDetail 等）。**选中某模型后，必须把 config 解析成对象、原样作为 llmConfig（或 ttsConfig/sttConfig）写入**——这等价于 UI 步骤2「选中模型自动复制默认参数」行为；若留空 llmConfig，等价于用户从未点开参数卡，模型将以无参方式调用，属漏配。返回 {rows:[...], count}。",
            json!({ "type": "object", "properties": {} }),
        ),
        tool(
            "agent_list_skills",
            "【模块发现】读取 skill_info，列出全部可用技能。返回 id/identifier/name/description/scenario/status/tags。\n用途：为 agent_ui_create 的 skillIds 选值（数组，M2 起数量不限）。优先选 status=1、description 与任务语义匹配的技能。返回 {rows:[...], count}。",
            json!({ "type": "object", "properties": {} }),
        ),
        tool(
            "agent_list_mcps",
            "【模块发现】读取 mcp_info，列出全部已接入 MCP 服务。返回 id/alias_name/mcp_name/protocol_type/status/is_active/scenario/description。\n用途：先在此找到目标 MCP 服务的 id，再调用 agent_list_mcp_tools 取其工具。agent_ui_create 的 mcpTools 以工具为最小单元 {mcpId, toolId}，服务数 M2 起不限。返回 {rows:[...], count}。",
            json!({ "type": "object", "properties": {} }),
        ),
        tool(
            "agent_list_mcp_tools",
            "【模块发现】给定 mcp_id，读取 mcp_tool_definition 返回该服务下全部工具（id/tool_code/display_name/description/is_active）。\n用途：从返回工具里挑相关工具，把 {mcpId: <mcp_id>, toolId: <工具 id>} 放进 agent_ui_create 的 mcpTools 数组（总工具数≤10）。",
            json!({ "type": "object", "properties": { "mcp_id": { "type": "string", "description": "来自 agent_list_mcps 的 MCP 服务 id" } }, "required": ["mcp_id"] }),
        ),
        tool(
            "agent_list_plugins",
            "【模块发现】读取 user_plugin_tool，列出全部本地插件（FaaS）。返回 id/name/identifier/description/runtime/enabled/scenario。\n用途：为 agent_ui_create 的 pluginIds 选值（数组，≤10）。返回 {rows:[...], count}。",
            json!({ "type": "object", "properties": {} }),
        ),
        tool(
            "agent_list_kbs",
            "【模块发现】读取 knowledge_base，列出全部知识库。返回 id/identifier/name/description/scenario/file_count。\n用途：为 agent_ui_create 的 kbIds 选值（数组，无上限）；绑定后智能体获得 native__kb_search 检索能力。合同/文档类智能体应优先绑定相关语料库。返回 {rows:[...], count}。",
            json!({ "type": "object", "properties": {} }),
        ),
        tool(
            "agent_list_scenarios",
            "【模块发现】读取 scenario_category（默认 scope='AGENT'），列出智能体场景分类 {id,scope,value,label}。\n用途：为 agent_ui_create 的 scenario 字段选 value（如 office-efficiency / data-analysis / dev-programming）。",
            json!({ "type": "object", "properties": { "scope": { "type": "string", "description": "场景域，默认 AGENT；可选 MCP/SKILL/KB" } } }),
        ),
        // —— 插件模块（百宝箱 → 插件）——
        tool(
            "plugin_list",
            "【插件·发现】列出全部本地插件（FaaS）。返回每行含 id/name/identifier/description/runtime/enabled/scenario。\n用途：为 agent_ui_create 的 pluginIds 选值（数组，≤10）；或定位 identifier 做编辑/删除。",
            json!({ "type": "object", "properties": { "scenario": { "type": "string", "description": "场景 key（可选，按场景过滤）" } } }),
        ),
        tool(
            "plugin_get",
            "【插件·查】按 id 查询单个插件（含 scriptContent 完整脚本）。",
            json!({ "type": "object", "properties": { "id": { "type": "string" } }, "required": ["id"] }),
        ),
        tool(
            "plugin_upsert",
            "【插件·自编写/增/改】创建或更新插件（id 空=新建）。\n这是「插件自编写」核心入口：把一段 run(params) 函数 + 头注释元数据写入 platform（落 user_plugin_tool 表，script_content 字段），平台以 custom__<identifier> 注册为智能体工具。\n【字段】id(可选,空则新建) / name(必填) / identifier(必填,slug,^[a-z0-9][a-z0-9_-]{1,47}$,不得含 native__/mcp__/skill__/custom__ 前缀) / description(必填) / runtime(必填,'python'|'bun'，注意：本系统无 node，TypeScript 用 'bun') / scriptContent(必填,用户核心代码，仅 run+头注释) / parametersSchema(必填,JSON Schema 对象) / dependencies(可选,依赖数组如['requests']) / sampleParams(可选,试跑示例参数) / enabled(可选,默认true) / timeoutSec(可选,秒,默认60,硬上限300) / scenario(可选)。\n【脚本范式】Python 头注释用 \"\"\"name/description/dependencies/parameters\"\"\"；Bun/TS 用 JSDoc /** ... */。函数签名固定 def run(params): / export async function run(params)。详见 Skill 内 scripts/ 目录的标准范式模板。",
            json!({ "type": "object", "properties": {
                "id": { "type": "string", "description": "空=新建，否则按 id 更新" },
                "name": { "type": "string" },
                "identifier": { "type": "string", "description": "slug，不含 custom__ 前缀" },
                "description": { "type": "string" },
                "runtime": { "type": "string", "enum": ["python", "bun"], "description": "脚本运行期（无 node）" },
                "scriptContent": { "type": "string", "description": "用户核心代码（run + 头注释）" },
                "parametersSchema": { "type": "object", "description": "JSON Schema 对象" },
                "dependencies": { "type": "array", "items": { "type": "string" } },
                "sampleParams": { "type": "object" },
                "enabled": { "type": "boolean" },
                "timeoutSec": { "type": "number" },
                "scenario": { "type": "string" }
            }, "required": ["name", "identifier", "description", "runtime", "scriptContent", "parametersSchema"] }),
        ),
        tool(
            "plugin_delete",
            "【插件·删】真实删除插件（级联清理 agent_plugin_ref；run_log 由 Rust 侧按需清理）。\n⚠️ 为真实不可逆删除，请显式传入 id，谨慎使用；测试数据清理请故意、显式进行，以便人工抽查留痕。",
            json!({ "type": "object", "properties": { "id": { "type": "string" } }, "required": ["id"] }),
        ),
        tool(
            "plugin_set_enabled",
            "【插件·启停】切换插件启用/禁用（enabled=0/1）。",
            json!({ "type": "object", "properties": { "id": { "type": "string" }, "enabled": { "type": "boolean" } }, "required": ["id", "enabled"] }),
        ),
        tool(
            "plugin_test",
            "【插件·试跑】端到端试跑插件：读 DB → 拼 Runner → 沙箱执行（python 走 micromamba，bun 走 bun）→ exit 42 依赖自愈 → 写 plugin_run_log。\n返回 PluginTestResult{ok,callId,durationMs,exitCode,result,stdout,stderr,depsInstalled,errorType,missingPackage,errorMessage,traceback}。params 缺省回退 sampleParams→{}。",
            json!({ "type": "object", "properties": { "pluginId": { "type": "string" }, "params": { "type": "object", "description": "试跑入参（覆盖 sampleParams）" } }, "required": ["pluginId"] }),
        ),
        tool(
            "plugin_extract_meta",
            "【插件·解析】从脚本头注释解析元数据（name/description/dependencies/parameters→JSON Schema），不落库。用于自编写时先校验/预览元数据。",
            json!({ "type": "object", "properties": { "runtime": { "type": "string", "enum": ["python", "bun"] }, "script": { "type": "string" } }, "required": ["runtime", "script"] }),
        ),
        tool(
            "plugin_list_run_logs",
            "【插件·日志】列出某插件最近执行日志（plugin_run_log，按时间倒序，limit 默认 50）。",
            json!({ "type": "object", "properties": { "pluginId": { "type": "string" }, "limit": { "type": "number" } }, "required": ["pluginId"] }),
        ),
        // —— 知识库模块 ——
        tool(
            "kb_list",
            "【KB·发现】列出全部知识库（knowledge_base）。返回 id/identifier/name/description/scenario/file_count。\n用途：为 agent_ui_create 的 kbIds 选值（数组，无上限）；绑定后智能体获得 native__kb_search 检索能力。",
            json!({ "type": "object", "properties": { "scenarioFilter": { "type": "string", "description": "场景 key（可选）" } } }),
        ),
        tool(
            "kb_get",
            "【KB·查】按 id 查询单个知识库（含派生 path）。",
            json!({ "type": "object", "properties": { "id": { "type": "string" } }, "required": ["id"] }),
        ),
        tool(
            "kb_create",
            "【KB·创建】新建知识库：建物理目录 + 写 knowledge_base 行 + 扫描初始资产。\n【字段】identifier(必填,唯一 slug,同时是磁盘目录名) / name(必填) / description(可选) / logo(可选) / scenario(可选场景 value)。",
            json!({ "type": "object", "properties": {
                "identifier": { "type": "string" },
                "name": { "type": "string" },
                "description": { "type": "string" },
                "logo": { "type": "string" },
                "scenario": { "type": "string" }
            }, "required": ["identifier", "name"] }),
        ),
        tool(
            "kb_update",
            "【KB·编辑】更新知识库元数据（名称/简介/Logo/场景/唯一标识）；identifier 变化会同步重命名物理目录。",
            json!({ "type": "object", "properties": {
                "id": { "type": "string" },
                "identifier": { "type": "string" },
                "name": { "type": "string" },
                "description": { "type": "string" },
                "logo": { "type": "string" },
                "scenario": { "type": "string" }
            }, "required": ["id", "name"] }),
        ),
        tool(
            "kb_delete",
            "【KB·删除】删除知识库：级联清理 LanceDB 向量段 + 删 knowledge_asset 行 + 删 knowledge_base 行 + 删物理目录。\n⚠️ 真实不可逆删除，请显式传入 id，谨慎使用；测试数据清理请故意、显式进行，以便人工抽查留痕。",
            json!({ "type": "object", "properties": { "id": { "type": "string" } }, "required": ["id"] }),
        ),
        tool(
            "kb_list_assets",
            "【KB·资产】列出某知识库全部资产（knowledge_asset）：id/name/type/fileExt/fileSize/filePath/digest/indexedAt。",
            json!({ "type": "object", "properties": { "kbId": { "type": "string" } }, "required": ["kbId"] }),
        ),
        tool(
            "kb_add_file",
            "【KB·新增文件】在知识库内写一段文本内容（如新建 Markdown），并自动 refreshAssets 触发增量索引同步（新增/变化资产 fire-and-forget 调 kb_sync_asset）。\n入参：kbId(必填) / relPath(必填,相对根目录路径如 docs/a.md) / content(必填,文本)。返回刷新后的 {ok,fileCount,fileSize}。",
            json!({ "type": "object", "properties": {
                "kbId": { "type": "string" },
                "relPath": { "type": "string", "description": "相对知识库根目录路径，如 docs/a.md" },
                "content": { "type": "string" }
            }, "required": ["kbId", "relPath", "content"] }),
        ),
        tool(
            "kb_import_file",
            "【KB·导入文件】向知识库导入二进制文件（落盘 + 触发索引）。content 以 base64 编码传入。\n入参：kbId(必填) / relPath(必填) / base64(必填)。返回刷新后的 {ok,fileCount,fileSize}。
代价：同 relPath 再导入会**覆盖**旧文件并重建该资产索引（旧向量作废）；base64 内容会经会话记录传输，别用它传机密文件。",
            json!({ "type": "object", "properties": {
                "kbId": { "type": "string" },
                "relPath": { "type": "string" },
                "base64": { "type": "string", "description": "文件字节的 base64" }
            }, "required": ["kbId", "relPath", "base64"] }),
        ),
        tool(
            "kb_create_folder",
            "【KB·建文件夹】在知识库内新建文件夹（仅落盘，不写库、不触发索引）。",
            json!({ "type": "object", "properties": { "kbId": { "type": "string" }, "relPath": { "type": "string" } }, "required": ["kbId", "relPath"] }),
        ),
        tool(
            "kb_remove_file",
            "【KB·移除文件】删除知识库内文件/目录：删磁盘条目 + deleteAssetsUnderPath 清库 + 对每个资产 fireKbRemoveAsset 同步删除 LanceDB 向量段（按 kb_id='..' AND asset_id='..' 谓词）。\n⚠️ 会同步删除已索引向量，请确认后操作。",
            json!({ "type": "object", "properties": { "kbId": { "type": "string" }, "relPath": { "type": "string" } }, "required": ["kbId", "relPath"] }),
        ),
        tool(
            "kb_rebuild_index",
            "【KB·重建索引】全量重建知识库向量索引（异步 spawn，含重入单飞保护；逐资产 force 重切重嵌）。返回 spawn 受理结果 {started,reason?}。进度经 Tauri 事件 agent-kb-index-progress 推送。
代价：全量重切重嵌，吃嵌入算力与时间，重建期间检索结果可能不完整；受理后的批次不可中断（重入有单飞保护，重复调用返回 started=false）。",
            json!({ "type": "object", "properties": { "kbId": { "type": "string" } }, "required": ["kbId"] }),
        ),
        tool(
            "kb_add_tag",
            "【KB·打标签·增】给指定资产（文件）追加一个标签（写入 knowledge_asset.meta_data.tags 数组；已存在则幂等忽略）。\n入参：kbId(必填) / assetId(必填,目标文件资产 id) / tag(必填,标签文本,自动 trim)。返回 {ok,existed,tags}（tags=操作后完整标签数组）。标签读取可经 kb_list_assets 的 metaData.tags。",
            json!({ "type": "object", "properties": {
                "kbId": { "type": "string", "description": "知识库 id" },
                "assetId": { "type": "string", "description": "目标文件资产 id（kb_list_assets 取）" },
                "tag": { "type": "string", "description": "标签文本" }
            }, "required": ["kbId", "assetId", "tag"] }),
        ),
        tool(
            "kb_remove_tag",
            "【KB·打标签·删】从指定资产移除一个标签（从 meta_data.tags 过滤掉）。\n入参：kbId(必填) / assetId(必填) / tag(必填)。返回 {ok,removed,tags}。
只改该资产的 meta_data.tags（可用 kb_add_tag 加回来），不动正文、文件与向量索引。",
            json!({ "type": "object", "properties": {
                "kbId": { "type": "string" },
                "assetId": { "type": "string" },
                "tag": { "type": "string" }
            }, "required": ["kbId", "assetId", "tag"] }),
        ),
        tool(
            "kb_rename_tag",
            "【KB·打标签·改】在指定资产内把某标签改名（保持原顺序）。\n入参：kbId(必填) / assetId(必填) / from(必填,原标签) / to(必填,新标签)。返回 {ok,renamed,tags}。",
            json!({ "type": "object", "properties": {
                "kbId": { "type": "string" },
                "assetId": { "type": "string" },
                "from": { "type": "string", "description": "原标签文本" },
                "to": { "type": "string", "description": "新标签文本" }
            }, "required": ["kbId", "assetId", "from", "to"] }),
        ),
        tool(
            "kb_get_tags",
            "【KB·打标签·查】读取指定资产（文件）当前的全部标签（解析 knowledge_asset.meta_data.tags 数组）。\n入参：kbId(必填) / assetId(必填,目标文件资产 id)。返回 {assetId,tags}（tags=该文件标签字符串数组）。Agent 判读/检索某文件主题时用。",
            json!({ "type": "object", "properties": {
                "kbId": { "type": "string", "description": "知识库 id" },
                "assetId": { "type": "string", "description": "目标文件资产 id（kb_list_assets 取）" }
            }, "required": ["kbId", "assetId"] }),
        ),
        // —— 记忆宫殿模块（设置 → 记忆宫殿）——
        tool(
            "memory_list",
            "【记忆·列】列出记忆宫殿全部记忆（agent_memories，全局视图；分类/关键词过滤在 UI 端做，这里透传 agentId/category/query 给后端）。返回 MemoryItem[]{id,agentId,sessionId,key,content,category,refCount,anchored,lastRecalledAt,createdAt,updatedAt}。",
            json!({ "type": "object", "properties": {
                "agentId": { "type": "string", "description": "归属智能体 id（可选，NULL=全局）" },
                "category": { "type": "string", "description": "分类枚举 decision/code_pattern/user_pref/architecture/fix/other" },
                "query": { "type": "string" }
            } }),
        ),
        tool(
            "memory_heatmap",
            "【记忆·热力图】按日聚合召回次数（agent_memory_events），返回 HeatmapPoint[]{date,count}。",
            json!({ "type": "object", "properties": { "agentId": { "type": "string" } } }),
        ),
        tool(
            "memory_anchor",
            "【记忆·锚定/自编写】新增或更新一条记忆（UPSERT，同 agentId+key 存在则更新 content/category 保留 refCount）。\n入参（即 AnchorMemoryInput）：agentId(可选) / sessionId(可选) / key(必填,短标题) / content(必填,记忆正文) / category(可选,默认 'other'，切勿留空依赖 SQL 默认 'general') / anchored(可选,默认 true)。",
            json!({ "type": "object", "properties": {
                "agentId": { "type": "string" },
                "sessionId": { "type": "string" },
                "key": { "type": "string" },
                "content": { "type": "string" },
                "category": { "type": "string", "description": "decision/code_pattern/user_pref/architecture/fix/other，默认 other" },
                "anchored": { "type": "boolean" }
            }, "required": ["key", "content"] }),
        ),
        tool(
            "memory_update",
            "【记忆·编辑】更新某条记忆（仅更新非空字段，key/content 变更后重算向量）。",
            json!({ "type": "object", "properties": {
                "id": { "type": "string" },
                "key": { "type": "string" },
                "content": { "type": "string" },
                "category": { "type": "string" }
            }, "required": ["id"] }),
        ),
        tool(
            "memory_delete",
            "【记忆·删除】删除一条记忆（DELETE agent_memories 级联清事件 + 删 LanceDB 向量）。\n⚠️ 真实不可逆删除，请显式传入 id，谨慎使用；测试数据清理请故意、显式进行，以便人工抽查留痕。",
            json!({ "type": "object", "properties": { "id": { "type": "string" } }, "required": ["id"] }),
        ),
        tool(
            "memory_recall",
            "【记忆·召回】手动召回一次（refCount+1、写 recall 事件、emit agent-memory-recalled）。返回更新后的 MemoryItem。",
            json!({ "type": "object", "properties": { "id": { "type": "string" } }, "required": ["id"] }),
        ),
        tool(
            "memory_list_candidates",
            "【记忆·蒸馏候选】列出待确认蒸馏候选（agent_memory_candidates status='pending'）。",
            json!({ "type": "object", "properties": {} }),
        ),
        tool(
            "memory_confirm_candidate",
            "【记忆·采纳候选】采纳一条蒸馏候选（过 M0 护栏+去噪后转入 agent_memories，候选置 confirmed）。",
            json!({ "type": "object", "properties": { "id": { "type": "string" } }, "required": ["id"] }),
        ),
        tool(
            "memory_reject_candidate",
            "【记忆·忽略候选】忽略一条蒸馏候选（候选置 rejected）。",
            json!({ "type": "object", "properties": { "id": { "type": "string" } }, "required": ["id"] }),
        ),
        // —— 技能模块（设置 → 技能中心 / skill-hub）——
        tool(
            "skill_list",
            "【技能·列表】枚举全部技能（无入参），返回 {count, rows}。\n\
本模块其余 skill_* 工具都要先有 id/identifier，发现已有技能只能从这里进。rows 每项含 id/identifier/name/description/status/scenario 等。\n\
典型用法：先 skill_list 拿到 identifier，再调 skill_get / skill_list_files / skill_read_file。",
            json!({ "type": "object", "properties": {} }),
        ),
        tool(
            "skill_get",
            "【技能·查】按 id 查单个技能（含 skillMarkdown 正文与 path）。",
            json!({ "type": "object", "properties": { "id": { "type": "string" } }, "required": ["id"] }),
        ),
        tool(
            "skill_upsert",
            "【技能·增/改】创建或更新技能并落盘（SKILL.md + 脚本 + 资源）。payload.skill 必填 identifier/name；可选 scripts:[{name,language,content}]、resources:[{name,dir,base64}]（dir 为空=根目录）。落盘先行再入库，与 skill-hub 页面完全一致；也可用于从文件数组导入（resources 传全部文件）。",
            json!({ "type": "object", "properties": {
                "skill": { "type": "object", "description": "SkillInfo：id?/identifier/name/description?/instruction?/skillMarkdown?/tags?/scenario?/status?" },
                "scripts": { "type": "array", "description": "可选脚本文件 [{name,language,content}]" },
                "resources": { "type": "array", "description": "可选资源文件 [{name,dir,base64}]" }
            }, "required": ["skill"] }),
        ),
        tool(
            "skill_delete",
            "【技能·删】按 id 真实删除技能（删库行 + 删磁盘目录），不可逆。",
            json!({ "type": "object", "properties": { "id": { "type": "string" } }, "required": ["id"] }),
        ),
        tool(
            "skill_set_status",
            "【技能·启停】切换启用状态（status: 1 启用 / 0 禁用）。",
            json!({ "type": "object", "properties": {
                "id": { "type": "string" },
                "status": { "type": "number", "description": "1 启用 / 0 禁用" }
            }, "required": ["id"] }),
        ),
        tool(
            "skill_list_files",
            "【技能·文件树】列出技能目录下全部文件树（目录优先、同名排序）。返回 {identifier, tree}。",
            json!({ "type": "object", "properties": {
                "identifier": { "type": "string" },
                "skillPath": { "type": "string", "description": "可选，技能物理路径（缺省用 skill_info.path）" }
            }, "required": ["identifier"] }),
        ),
        tool(
            "skill_read_file",
            "【技能·读文件】读取技能目录下某文件内容，返回 base64（relPath 相对技能根目录，如 scripts/main.py）。",
            json!({ "type": "object", "properties": {
                "identifier": { "type": "string" },
                "relPath": { "type": "string" },
                "skillPath": { "type": "string" }
            }, "required": ["identifier", "relPath"] }),
        ),
        tool(
            "skill_write_file",
            "【技能·写文件】覆盖写入技能目录下某文本文件（relPath 相对技能根目录）。",
            json!({ "type": "object", "properties": {
                "identifier": { "type": "string" },
                "relPath": { "type": "string" },
                "content": { "type": "string", "description": "文本文件内容" },
                "skillPath": { "type": "string" }
            }, "required": ["identifier", "relPath", "content"] }),
        ),
        tool(
            "skill_export",
            "【技能·导出】把技能目录打包为 ZIP，返回 base64（供导出/备份）。",
            json!({ "type": "object", "properties": {
                "identifier": { "type": "string" },
                "skillPath": { "type": "string" }
            }, "required": ["identifier"] }),
        ),
        tool(
            "skill_import",
            "【技能·导入】从 ZIP(base64) 或扁平文件数组导入技能并落盘+入库。payload: identifier/name 必填；可选 description/scenario/tags/skillMarkdown/zipBase64/files:[{relPath,base64}]（与 skill-hub 导入弹窗同款：SKILL.md→skillMarkdown，logo.*→根目录）。",
            json!({ "type": "object", "properties": {
                "identifier": { "type": "string" },
                "name": { "type": "string" },
                "description": { "type": "string" },
                "scenario": { "type": "string" },
                "tags": { "type": "array", "items": { "type": "string" } },
                "skillMarkdown": { "type": "string" },
                "zipBase64": { "type": "string", "description": "ZIP 压缩包 base64（与 files 二选一）" },
                "files": { "type": "array", "description": "扁平文件数组 [{relPath, base64}]" }
            }, "required": ["identifier", "name"] }),
        ),
        // ---------------- 服务器托管层（HostAuthz 独立授权域；凭证永不回传明文） ----------------
        tool(
            "server_host_list",
            "【服务器·列表】列出全部已录入的服务器档案（名称/地址/端口/登录用户/认证指纹/路径白黑名单/提权策略/自动模式），含凭证指纹 hint 但永不回传明文。本模块枚举入口（每模块必有 *_list）。",
            json!({ "type": "object", "properties": {} }),
        ),
        tool(
            "server_host_get",
            "【服务器·详情】按 id 查单个服务器档案（完整策略字段 + 凭证指纹）。",
            json!({ "type": "object", "properties": { "id": { "type": "string" } }, "required": ["id"] }),
        ),
        tool(
            "server_host_save",
            "【服务器·保存】新增/编辑服务器档案（upsert）。字段 camelCase：id(必填,调用方生成 srv_ 前缀)/name/host/port/user 必填；authType(password|private_key|private_key_passphrase)；pathAllow/pathDeny(远端路径黑白名单 JSON 数组，deny 优先)；localPathAllow(本地侧白名单，空=绑定工作空间)；defaultCwd；sudoMode(none|sudo_cmd|sudo_full)/sudoUser；hostAutoMode(strict|balanced|auto)；l3Policy(reject|single_shot)；tags/note。\n⚠️ 凭证红线：本工具【不接收】secret/keyPassphrase——凭证录入或修改只能在 App「百宝箱 → 服务器」UI 进行（明文经外部 Agent 会话记录会泄露）。新建服务器请先让用户在 UI 录入凭证；编辑时省略 secret 即保留原凭证。",
            json!({ "type": "object", "properties": {
                "id": { "type": "string" }, "name": { "type": "string" }, "host": { "type": "string" },
                "port": { "type": "number" }, "user": { "type": "string" },
                "authType": { "type": "string", "description": "password|private_key|private_key_passphrase" },
                "pathAllow": { "type": "array", "items": { "type": "string" } },
                "pathDeny": { "type": "array", "items": { "type": "string" } },
                "localPathAllow": { "type": "array", "items": { "type": "string" } },
                "defaultCwd": { "type": "string" },
                "sudoMode": { "type": "string", "description": "none|sudo_cmd|sudo_full" },
                "sudoUser": { "type": "string" },
                "hostAutoMode": { "type": "string", "description": "strict|balanced|auto" },
                "allowGrantMemory": { "type": "boolean" },
                "l3Policy": { "type": "string", "description": "reject|single_shot" },
                "tags": { "type": "array", "items": { "type": "string" } },
                "note": { "type": "string" }
            }, "required": ["id", "name", "host", "user"] }),
        ),
        tool(
            "server_host_delete",
            "【服务器·删除】删除服务器档案 + 凭证密文 + agent_server_ref 绑定引用（级联）；host_grant/审计日志按 run 生命周期保留。不可逆。",
            json!({ "type": "object", "properties": { "id": { "type": "string" } }, "required": ["id"] }),
        ),
        tool(
            "server_host_test_connection",
            "【服务器·测试连接】russh 真实 SSH 握手 + whoami/uname/$HOME 三连，返回 {ok, loginUser, osHint, home, latencyMs, error}。凭证【仅用已存密文】——本通道不接收凭证明文（secret/keyPassphrase 已禁用），新服务器请先在 UI 录入凭证。入参：id/name/host/user 必填。",
            json!({ "type": "object", "properties": {
                "id": { "type": "string" }, "name": { "type": "string" }, "host": { "type": "string" },
                "port": { "type": "number" }, "user": { "type": "string" },
                "authType": { "type": "string" }
            }, "required": ["id", "name", "host", "user"] }),
        ),
        tool(
            "agent_server_bind",
            "【服务器·绑定】把服务器绑定到智能体（agent_server_ref 先删后插；serverIds 第一个为 primary/默认 Host；空数组=全部解绑）。绑定后该 Agent 注册 12 个 host__* 工具（终端命令/SFTP 文件同步，走 HostAuthz 独立授权域，与本机审批边界互不影响）；未绑定时工具不注册。返回该 Agent 当前绑定清单（serverId/role/name/host/port/loginUser）。",
            json!({ "type": "object", "properties": {
                "agentId": { "type": "string" },
                "serverIds": { "type": "array", "items": { "type": "string" } }
            }, "required": ["agentId", "serverIds"] }),
        ),
        /* ------------- S3 批次3（§8）：小分队（Squad）工具族 ------------- */
        tool(
            "squad_list",
            "【小分队·列表】列出全部小分队（id/name/模式/描述/unique_id/主管/更新时间/成员数）。",
            json!({ "type": "object", "properties": {} }),
        ),
        tool(
            "squad_get",
            "【小分队·详情】查看一个小分队的定义与成员编制（角色/人设/工具面/依赖/主管标记）。squadId 可用内部 id 或 unique_id。",
            json!({ "type": "object", "properties": { "squadId": { "type": "string" } }, "required": ["squadId"] }),
        ),
        tool(
            "squad_run",
            "【小分队·运行】触发一次协作任务。prompt（可选）覆盖 schedule_prompt；contract（可选，数组）=外部直接给委派计划 [{title,assignee,instruction?,dependsOn?,expectedArtifacts?}]——跳过主管规划与 L1 门禁（视为已批准）；wait（默认 true）=阻塞至终态；wait=false 立即返回 sessionId 由调用方轮询 squad_get_session。",
            json!({ "type": "object", "properties": {
                "squadId": { "type": "string" },
                "prompt": { "type": "string" },
                "contract": { "type": "array", "items": { "type": "object" } },
                "wait": { "type": "boolean" }
            }, "required": ["squadId"] }),
        ),
        tool(
            "squad_get_session",
            "【小分队·会话】查看协作会话（状态/黑板 board_json/合同 contract_json/交付包 pack_json/汇总 snapshot）。sessionId 或 squadId（取最新会话）。",
            json!({ "type": "object", "properties": {
                "squadId": { "type": "string" }, "sessionId": { "type": "string" }
            } }),
        ),
        tool(
            "squad_list_rounds",
            "【小分队·黑板】按时间列出会话全部轮次（发言/子任务/交接/门禁/汇总/metrics）。sessionId 或 squadId。",
            json!({ "type": "object", "properties": {
                "squadId": { "type": "string" }, "sessionId": { "type": "string" },
                "limit": { "type": "number" }
            } }),
        ),
        tool(
            "squad_submit_decision",
            "【小分队·HITL 应答】三门禁决议：gate=plan（approve/reject）| checkpoint（continue/rework）| delivery（approve/reject）。sessionId 或 squadId。",
            json!({ "type": "object", "properties": {
                "squadId": { "type": "string" }, "sessionId": { "type": "string" },
                "gate": { "type": "string", "description": "plan|checkpoint|delivery" },
                "decision": { "type": "string", "description": "approve|reject|continue|rework" }
            }, "required": ["gate", "decision"] }),
        ),
        tool(
            "squad_cancel",
            "【小分队·取消】取消该小分队全部活跃会话（squad 级取消信号贯穿成员 run），终态 cancelled。
取消不可回退：成员已执行掉的工具副作用不撤销；已产出的轮次与产物保留，台账记 cancelled/user_cancel。",
            json!({ "type": "object", "properties": { "squadId": { "type": "string" } }, "required": ["squadId"] }),
        ),
        tool(
            "squad_pause",
            "【小分队·暂停】完成当前节点后在波次/层/发言轮边界挂起（状态 paused）。",
            json!({ "type": "object", "properties": { "squadId": { "type": "string" } }, "required": ["squadId"] }),
        ),
        tool(
            "squad_resume",
            "【小分队·恢复】缺省=同进程解除暂停继续；带 sessionId=跨进程重入续跑（从 BoardState+Contract 恢复，done 跳过、其余从头重跑、handoff 覆盖写——crash 恢复路径，仅编排式）。",
            json!({ "type": "object", "properties": {
                "squadId": { "type": "string" }, "sessionId": { "type": "string" }
            }, "required": ["squadId"] }),
        ),
        tool(
            "squad_talk_to_task",
            "【小分队·预嘱】对等待中（未启动）的任务提前布置要求（pre_talk，§4.11.2），任务启动时合并进其指令最高优先级段。content 建议用 ASCII。",
            json!({ "type": "object", "properties": {
                "squadId": { "type": "string" }, "sessionId": { "type": "string" },
                "taskId": { "type": "string" }, "content": { "type": "string" }
            }, "required": ["taskId", "content"] }),
        ),
        tool(
            "squad_inject_to_task",
            "【小分队·打断】向运行中的成员打断插话（§4.11.3 live inject，下一安全点注入 user 消息）。mode=soft|hard（默认 soft）。content 建议用 ASCII。",
            json!({ "type": "object", "properties": {
                "squadId": { "type": "string" }, "sessionId": { "type": "string" },
                "taskId": { "type": "string" }, "content": { "type": "string" },
                "mode": { "type": "string", "description": "soft|hard" }
            }, "required": ["taskId", "content"] }),
        ),
        tool(
            "squad_broadcast_note",
            "【小分队·广播】「告诉团队」：写 board.decisions（scope 决策卡）+ 黑板系统行（§4.11.4）。对运行中会话追加约束时优先用 squad_inject_to_task 定向打断。",
            json!({ "type": "object", "properties": {
                "squadId": { "type": "string" }, "sessionId": { "type": "string" },
                "note": { "type": "string" }
            }, "required": ["note"] }),
        ),
        tool(
            "squad_export_pack",
            "【小分队·导出】导出会话交付包：pack 完整 JSON + 人类可读 Markdown 文本（调用方自行落盘）。",
            json!({ "type": "object", "properties": {
                "squadId": { "type": "string" }, "sessionId": { "type": "string" }
            } }),
        ),
        tool(
            "squad_anchor_memory",
            "【小分队·记忆】锚定团队黑板记忆（同 squad+agent+key 强化计数，否则新建）；后续 load_squad 按引用热度召回注入成员系统提示。",
            json!({ "type": "object", "properties": {
                "squadId": { "type": "string" },
                "agentId": { "type": "string" },
                "sessionId": { "type": "string" },
                "key": { "type": "string" },
                "content": { "type": "string" },
                "category": { "type": "string" }
            }, "required": ["squadId", "key", "content"] }),
        ),
    ])
}

fn tool(name: &str, description: &str, input_schema: Value) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": input_schema
    })
}


/* ============================ F001 信任协议（配对制鉴权） ============================ */
//
// 语义（2026-10-02 用户定案，详见 .workspace/.fix/F001.md）：
// - `Authorization: Bearer <device_token>` 命中已配对设备 → 放行（设备令牌服务端只存 SHA-256 哈希）；
// - 无凭证时：带 Origin 头（浏览器页面，无法静默抑制）一律 403；本机回环且本机信任 → 放行；其余 401；
// - `/pair` 配对端点：设置页发起 2 分钟配对窗口并显示 6 位码，客户端凭码换取设备专属 Token（仅此一次返回明文）；
// - 监听地址 `mcp_bind_addr`（默认 127.0.0.1，可切 0.0.0.0 内网互通，切换即强制依赖配对信任）。

use rand::{Rng, RngCore};
use sha2::{Digest, Sha256};

const PAIR_WINDOW_MS: i64 = 120_000;
const PAIR_MAX_ATTEMPTS: u32 = 5;
const DEFAULT_DEVICE_NAME: &str = "本机默认";
const TOKEN_FILE_NAME: &str = "mcp-token.txt";

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn sha256_hex(s: &str) -> String {
    let mut h = Sha256::new();
    h.update(s.as_bytes());
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::thread_rng().fill_bytes(&mut buf);
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// 配对会话：设置页 `mcp_pairing_start` 发起，`/pair` 消费。
struct PairingSession {
    code: String,
    expires_at_ms: i64,
    attempts: u32,
}

static PAIRING: OnceLock<Mutex<Option<PairingSession>>> = OnceLock::new();
fn pairing_slot() -> &'static Mutex<Option<PairingSession>> {
    PAIRING.get_or_init(|| Mutex::new(None))
}

/// 鉴权决策（纯函数）：无凭证时——浏览器页面（带 Origin）必拒；本机回环且本机信任放行；其余拒。
/// 带 token 的请求不走本函数（命中即放行、不命中直接拒，不回退本机信任——伪造/已吊销凭证不应混过）。
fn decide_access(has_origin: bool, is_loopback: bool, local_trust: bool) -> bool {
    if has_origin {
        return false;
    }
    is_loopback && local_trust
}

/// 鉴权结果：Device=命中已配对设备（记 last_seen）；LocalTrust=本机回环免凭证；Deny=拒绝。
enum Access {
    Device(String),
    LocalTrust,
    Deny,
}

async fn authorize(
    app: &AppHandle,
    headers: &HashMap<String, String>,
    is_loopback: bool,
    local_trust: bool,
) -> Access {
    let token = headers
        .get("authorization")
        .and_then(|v| v.strip_prefix("Bearer ").map(|s| s.trim().to_string()))
        .filter(|s| !s.is_empty());

    let Some(token) = token else {
        return if decide_access(headers.contains_key("origin"), is_loopback, local_trust) {
            Access::LocalTrust
        } else {
            Access::Deny
        };
    };

    let Ok(pool) = get_pool(app).await else {
        return Access::Deny;
    };
    let hash = sha256_hex(&token);
    let hit = sqlx::query("SELECT id FROM mcp_paired_device WHERE token_hash = ?")
        .bind(&hash)
        .fetch_optional(&pool)
        .await
        .ok()
        .flatten();
    match hit {
        Some(row) => match row.try_get::<String, _>("id") {
            Ok(id) => Access::Device(id),
            Err(_) => Access::Deny,
        },
        // 带了凭证却不匹配：明确拒绝（含已吊销设备），不回退本机信任
        None => Access::Deny,
    }
}

/// 配对码校验（纯函数，可单测）：未配对 / 过期 / 超限 / 错码。
fn check_pair(code: &str, sess: Option<&PairingSession>, now_ms: i64) -> Result<(), &'static str> {
    let Some(s) = sess else {
        return Err("未进入配对模式：请先在 WorkDuo 设置→安全中心 发起配对");
    };
    if now_ms > s.expires_at_ms {
        return Err("配对码已过期，请在 WorkDuo 重新发起配对");
    }
    if s.attempts >= PAIR_MAX_ATTEMPTS {
        return Err("尝试次数过多，请在 WorkDuo 重新发起配对");
    }
    if s.code != code {
        return Err("配对码错误");
    }
    Ok(())
}

/// /pair 配对端点：{name, code} → 200 {ok, token, deviceId, name, fingerprint}；失败 4xx/5xx。
async fn handle_pair(app: &AppHandle, body: &[u8]) -> Result<Value, (&'static str, String)> {
    let parsed: Value = serde_json::from_slice(body)
        .map_err(|_| ("400 Bad Request", "请求体不是合法 JSON".to_string()))?;
    let name_raw = parsed
        .get("name")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("未命名设备");
    let name: String = name_raw.chars().take(64).collect();
    let code = parsed
        .get("code")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();

    // 校验配对码（错码计次；过期/超限要求重新发起）
    let mut wrong_code = false;
    let check_err: Option<&'static str> = {
        let mut guard = pairing_slot().lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_mut() {
            None => Some(check_pair(&code, None, now_ms()).unwrap_err()),
            Some(s) => match check_pair(&code, Some(s), now_ms()) {
                Ok(()) => None,
                Err(e) => {
                    if e == "配对码错误" {
                        s.attempts += 1;
                        wrong_code = true;
                    }
                    Some(e)
                }
            },
        }
    };
    if let Some(msg) = check_err {
        if wrong_code {
            tracing::warn!("[mcp] 配对码错误（peer loopback=?）");
        }
        return Err(("403 Forbidden", msg.to_string()));
    }

    let token = random_hex(32);
    let hash = sha256_hex(&token);
    let fingerprint: String = hash.chars().take(8).collect();
    let id = random_hex(16);
    let pool = get_pool(app)
        .await
        .map_err(|e| ("500 Internal Server Error", format!("数据库未就绪：{e}")))?;
    sqlx::query(
        "INSERT INTO mcp_paired_device (id, name, token_hash, fingerprint, created_at, last_seen) VALUES (?,?,?,?,?,?)",
    )
    .bind(&id)
    .bind(&name)
    .bind(&hash)
    .bind(&fingerprint)
    .bind(now_ms())
    .bind(now_ms())
    .execute(&pool)
    .await
    .map_err(|e| ("500 Internal Server Error", format!("设备入库失败：{e}")))?;
    *pairing_slot().lock().unwrap_or_else(|e| e.into_inner()) = None;
    tracing::info!("[mcp] 设备配对成功：{name}（指纹 {fingerprint}）");

    // 实时通知前端：设置页配对弹窗立即显示成功并自动关闭（F001 交互闭环）
    let _ = app.emit(
        "mcp-pairing-success",
        json!({ "deviceId": &id, "name": &name, "fingerprint": &fingerprint }),
    );

    Ok(json!({
        "ok": true,
        "token": token,
        "deviceId": &id,
        "name": &name,
        "fingerprint": &fingerprint,
        "usage": "在客户端 mcpServers 配置加 headers: { Authorization: \"Bearer <token>\" }"
    }))
}

/// 确保存在「本机默认」设备，并把明文 token 写入用户数据目录文件（本机编码工具显式携带用）。
/// 文件仅在创建设备时写入；用户删除文件后可吊销「本机默认」并重启应用重新生成。
async fn ensure_default_device(app: &AppHandle) -> Result<(), String> {
    let pool = get_pool(app).await.map_err(|e| e.to_string())?;
    let have: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mcp_paired_device WHERE name = ?")
        .bind(DEFAULT_DEVICE_NAME)
        .fetch_one(&pool)
        .await
        .map_err(|e| e.to_string())?;
    if have > 0 {
        return Ok(());
    }
    let token = random_hex(32);
    let hash = sha256_hex(&token);
    let fingerprint: String = hash.chars().take(8).collect();
    let id = random_hex(16);
    sqlx::query(
        "INSERT INTO mcp_paired_device (id, name, token_hash, fingerprint, created_at, last_seen) VALUES (?,?,?,?,?,?)",
    )
    .bind(&id)
    .bind(DEFAULT_DEVICE_NAME)
    .bind(&hash)
    .bind(&fingerprint)
    .bind(now_ms())
    .bind(now_ms())
    .execute(&pool)
    .await
    .map_err(|e| e.to_string())?;
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("无法定位数据目录：{e}"))?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建数据目录失败：{e}"))?;
    let file = dir.join(TOKEN_FILE_NAME);
    std::fs::write(&file, format!("{token}\n"))
        .map_err(|e| format!("写入本机 token 文件失败：{e}"))?;
    tracing::info!("[mcp] 本机默认设备已创建，token 文件：{}", file.display());
    Ok(())
}

/* --------------------------- 设备管理命令（设置→安全中心） --------------------------- */

#[tauri::command]
pub fn mcp_pairing_start() -> Result<Value, String> {
    let code: String = format!("{:06}", rand::thread_rng().gen_range(0..1_000_000));
    *pairing_slot().lock().unwrap_or_else(|e| e.into_inner()) = Some(PairingSession {
        code: code.clone(),
        expires_at_ms: now_ms() + PAIR_WINDOW_MS,
        attempts: 0,
    });
    tracing::info!("[mcp] 发起配对：2 分钟窗口已开启");
    Ok(json!({ "code": code, "expiresInMs": PAIR_WINDOW_MS }))
}

#[tauri::command]
pub async fn mcp_pairing_devices(app: AppHandle) -> Result<Vec<Value>, String> {
    let pool = get_pool(&app).await.map_err(|e| e.to_string())?;
    let rows = sqlx::query(
        "SELECT id, name, fingerprint, created_at, last_seen FROM mcp_paired_device ORDER BY created_at ASC",
    )
    .fetch_all(&pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(rows
        .iter()
        .map(|r| {
            json!({
                "id": r.try_get::<String, _>("id").unwrap_or_default(),
                "name": r.try_get::<String, _>("name").unwrap_or_default(),
                "fingerprint": r.try_get::<String, _>("fingerprint").unwrap_or_default(),
                "createdAt": r.try_get::<i64, _>("created_at").unwrap_or_default(),
                "lastSeen": r.try_get::<i64, _>("last_seen").unwrap_or_default(),
            })
        })
        .collect())
}

#[tauri::command]
pub async fn mcp_pairing_revoke(app: AppHandle, id: String) -> Result<bool, String> {
    let pool = get_pool(&app).await.map_err(|e| e.to_string())?;
    let res = sqlx::query("DELETE FROM mcp_paired_device WHERE id = ?")
        .bind(&id)
        .execute(&pool)
        .await
        .map_err(|e| e.to_string())?;
    let revoked = res.rows_affected() > 0;
    if revoked {
        tracing::info!("[mcp] 设备已吊销：{id}");
    }
    Ok(revoked)
}

#[tauri::command]
pub async fn mcp_pairing_rename(app: AppHandle, id: String, name: String) -> Result<bool, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("设备名不能为空".to_string());
    }
    let name: String = name.chars().take(64).collect();
    let pool = get_pool(&app).await.map_err(|e| e.to_string())?;
    let res = sqlx::query("UPDATE mcp_paired_device SET name = ? WHERE id = ?")
        .bind(&name)
        .bind(&id)
        .execute(&pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(res.rows_affected() > 0)
}

/// 统一 JSON 响应写出（严格单 \r\n\r\n 分隔，Content-Length 与实体一致）。
fn write_json(stream: &mut TcpStream, status: &str, payload: &Value) {
    let body = serde_json::to_vec(payload).unwrap_or_default();
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&body);
}

#[cfg(test)]
mod trust_tests {
    use super::*;

    #[test]
    fn decide_access_matrix() {
        // 浏览器页面（带 Origin）无论本机/远程一律拒
        assert!(!decide_access(true, true, true));
        assert!(!decide_access(true, false, true));
        // 本机回环 + 本机信任 → 放行；本机信任关 → 拒
        assert!(decide_access(false, true, true));
        assert!(!decide_access(false, true, false));
        // 远程无凭证 → 拒
        assert!(!decide_access(false, false, true));
    }

    #[test]
    fn pair_code_lifecycle() {
        let s = PairingSession { code: "123456".into(), expires_at_ms: 1_000, attempts: 0 };
        // 未进入配对模式
        assert!(check_pair("123456", None, 0).is_err());
        // 过期
        assert!(check_pair("123456", Some(&s), 1_001).is_err());
        // 错码
        assert!(check_pair("000000", Some(&s), 500).is_err());
        // 正确
        assert!(check_pair("123456", Some(&s), 500).is_ok());
        // 超限锁定
        let locked = PairingSession { code: "123456".into(), expires_at_ms: 1_000, attempts: PAIR_MAX_ATTEMPTS };
        assert!(check_pair("123456", Some(&locked), 500).is_err());
    }

    #[test]
    fn token_hash_is_deterministic() {
        let h1 = sha256_hex("abc");
        assert_eq!(h1, sha256_hex("abc"));
        assert_ne!(h1, sha256_hex("abd"));
        assert_eq!(h1.chars().take(8).count(), 8);
    }
}

#[cfg(test)]
mod progress_shape_tests {
    use super::*;

    /// 观测面键名契约：`agent_get_run_progress.lastTool` 必须真读得到工具名。
    ///
    /// 断言取的是**真实序列化出来的事件载荷**（`AgentEventPayload` + `ToolStep`），
    /// 不是手写的 JSON——手写的这份永远绿：字段加 `#[serde(rename_all="camelCase")]`
    /// 那天（M0 之前就有）描述里的承诺就断了，而单元层没人发现。
    #[test]
    fn last_tool_reads_the_serialized_tool_step() {
        let payload = crate::agent::events::AgentEventPayload {
            event_type: "tool_started".into(),
            step: Some(crate::agent::types::ToolStep {
                call_id: "c1".into(),
                tool_name: "native__execute_command".into(),
                status: "running".into(),
                sensitive: false,
                args: None,
                result: None,
                duration_ms: None,
                created_at: 1,
                step: Some(1),
                op: None,
                path: None,
                lines_added: None,
                lines_removed: None,
            }),
            chunk: None,
            message: None,
            seq: None,
            plan: None,
            intent: None,
            host_output: None,
        };
        let v = serde_json::to_value(&payload).unwrap();
        // 先确认序列化形状就是 camelCase（这一步红说明有人改了 ToolStep 的 serde 属性）
        assert!(
            v.get("step").and_then(|s| s.get("toolName")).is_some(),
            "ToolStep 序列化后没有 toolName 键，判据得跟着改：{v}"
        );
        assert_eq!(
            last_tool_of(Some(&v)).as_deref(),
            Some("native__execute_command"),
            "描述承诺 lastTool=最近一次工具调用名，读不到就是对外契约的假绿"
        );
        // 反例要能给出不同答案：没有 step 段的事件不得凭空报出一个工具名
        let no_step = serde_json::json!({ "type": "tool_finished" });
        assert_eq!(last_tool_of(Some(&no_step)), None);
        assert_eq!(last_tool_of(None), None);
    }
}
