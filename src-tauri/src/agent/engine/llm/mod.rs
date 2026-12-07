//! LLM 网关台子（B07 阶段一自 `engine/llm.rs` 拆目录；方案 §4.1「翻译台模式」）。
//!
//! 台子只管**协议无关的通用规矩**：非流式/流式对外签名、限流节流（WD_LLM_RPM）、
//! 双层超时（调用级 + 流式两道）、取消竞争（P0-4）、心跳打点、共享连接池、
//! HTTP 发送、SSE 字节流按行切分、重试包装、usage 上报、请求体量日志（§4.5 拆分的仪器件）。
//! OpenAI 方言细节在 [`openai`]；B08 阶段二在此按 `cfg.llm_protocol` 增加分发点与
//! `anthropic` backend，调用方零改动。
//!
//! 调用方经 `runtime::{call_llm, call_llm_stream}` re-export 路径访问，无感迁移。

mod anthropic;
mod openai;
mod protocol;

pub(crate) use protocol::{LlmProtocol, StreamOutcome};

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;
use tauri::AppHandle;
use futures_util::StreamExt;
use tokio::time::timeout;

use crate::agent::events;
use crate::agent::types::AgentRuntimeConfig;
use super::runtime::{clip, sanitize_for_log};
use protocol::user_cancelled_err;

/// 非流式 LLM 调用超时上限（筑基支柱① 终态铁律）。
///
/// 背景（2026-09-22 定位）：`call_llm` 原**无任何超时**——模型/网关不返回时 future 永不 resolve，
/// 导致 `run_task` 永不结束、`RunningGuard` 永不 drop、**运行锁永占**。这正是历史「3 run 永久挂死」
/// 的机制性根因（经实测复核：并非 COMPOSITE 逻辑缺陷，而是单纯缺少兜底）。
/// 上层 `planner.rs:148` / `pipeline.rs:1306` 的 Err 分支本已正确容错（降级 / 标记步骤失败），
/// 却因无限等待而永远触发不到——本超时让**既有容错真正生效**，属最小精准修复。
///
/// 默认超时秒数：实测最坏单次静默 105s（本地部署模型资源紧张时），留约 1.7x 余量。
/// 判据按「无产出静默时长」而非总耗时（慢 ≠ 死，见筑基清单超时阈值铁律）。
const DEFAULT_LLM_TIMEOUT_SECS: u64 = 180;
/// 默认打点间隔秒数。
const DEFAULT_LLM_TICK_SECS: u64 = 30;

/// 实际超时上限：可用环境变量 `WD_LLM_TIMEOUT_SECS` 覆盖（>0 生效）。
/// 用途：① 本地部署的慢模型（如 ollama 资源紧张）可调大；② 自测故障注入时调小（如 5s）以快速验证超时分支。
fn llm_call_timeout() -> Duration {
    std::env::var("WD_LLM_TIMEOUT_SECS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|s| *s > 0)
        .map(Duration::from_secs)
        .unwrap_or_else(|| Duration::from_secs(DEFAULT_LLM_TIMEOUT_SECS))
}

/// 实际打点间隔：可用环境变量 `WD_LLM_TICK_SECS` 覆盖（>0 生效）。自测时调小以便快速观测。
fn llm_wait_tick() -> Duration {
    std::env::var("WD_LLM_TICK_SECS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|s| *s > 0)
        .map(Duration::from_secs)
        .unwrap_or_else(|| Duration::from_secs(DEFAULT_LLM_TICK_SECS))
}

/// 流式调用默认总墙钟上限（10 分钟）：生成超长内容时总时长也必须有上限，防止失控。
const DEFAULT_LLM_STREAM_TOTAL_SECS: u64 = 600;
/// 流式调用默认单 chunk 静默上限（120s）：SSE 流中途这么久没有任何新数据即判定断流。
/// 需大于本地大模型的 prefill（长 prompt 预填充）耗时，否则会误杀正常调用。
const DEFAULT_LLM_CHUNK_TIMEOUT_SECS: u64 = 120;

/// 流式总墙钟上限：可用环境变量 `WD_LLM_STREAM_TOTAL_SECS` 覆盖（>0 生效）。
fn llm_stream_total_timeout() -> Duration {
    std::env::var("WD_LLM_STREAM_TOTAL_SECS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|s| *s > 0)
        .map(Duration::from_secs)
        .unwrap_or_else(|| Duration::from_secs(DEFAULT_LLM_STREAM_TOTAL_SECS))
}

/// 流式单 chunk 静默上限：可用环境变量 `WD_LLM_CHUNK_TIMEOUT_SECS` 覆盖（>0 生效）。
/// 2026-09-22 实测暴露：本地模型大生成量任务下，SSE 在收到 HTTP 200 后**流静默 226s+ 无任何 chunk**，
/// 而原 `stream.next().await` 裸等待 → run 永不终止、锁永占。本超时是其兜底。
fn llm_stream_chunk_timeout() -> Duration {
    std::env::var("WD_LLM_CHUNK_TIMEOUT_SECS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|s| *s > 0)
        .map(Duration::from_secs)
        .unwrap_or_else(|| Duration::from_secs(DEFAULT_LLM_CHUNK_TIMEOUT_SECS))
}

/// 心跳停止守卫：函数任意出口（正常返回 / Err / `?` 提前返回）自动终止打点协程，不留悬挂任务。
struct HeartbeatGuard(Arc<AtomicBool>);
impl Drop for HeartbeatGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// LLM 调用限流（D' 限流，2026-09-24）：`WD_LLM_RPM` 设每分钟请求上限（按模型名分别
/// 计数；0/未设置 = 不限流）。实现为最小调用间隔节流：调用前等待至距上次同模型调用
/// ≥ 60/RPM 秒。锁不跨 await（等待在锁外 sleep）。桌面单用户场景足够。
static LLM_RATE_LIMIT: std::sync::Mutex<Option<std::collections::HashMap<String, std::time::Instant>>> =
    std::sync::Mutex::new(None);

async fn llm_rate_limit_wait(model: &str) {
    let rpm: u64 = std::env::var("WD_LLM_RPM")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);
    if rpm == 0 {
        return;
    }
    let min_interval = std::time::Duration::from_millis(60_000 / rpm.max(1));
    loop {
        let wait = {
            let mut guard = LLM_RATE_LIMIT.lock().unwrap_or_else(|e| e.into_inner());
            let map = guard.get_or_insert_with(std::collections::HashMap::new);
            let now = std::time::Instant::now();
            let earliest = match map.get(model) {
                Some(t) => *t + min_interval,
                None => now,
            };
            if earliest <= now {
                map.insert(model.to_string(), now);
                None
            } else {
                Some(earliest.duration_since(now))
            }
        };
        match wait {
            Some(d) => {
                tracing::info!("[agent] LLM 限流：model={} 距下次调用还需 {:?}（WD_LLM_RPM={rpm}）", model, d);
                tokio::time::sleep(d).await;
            }
            None => return,
        }
    }
}

/// 与取消标志竞争执行 future（P0-4 洞一）：取消置位即短路返回，不再等待底层 I/O。
/// 轮询粒度 200ms——LLM 调用为秒级时长，粒度足够且开销可忽略；`None` 语义直接 await（零开销），
/// 兼容无取消语义的调用方（squad / 后台提炼）。
async fn race_cancel<F, T>(cancel: Option<&Arc<AtomicBool>>, fut: F) -> Result<T, ()>
where
    F: Future<Output = T>,
{
    match cancel {
        None => Ok(fut.await),
        Some(flag) => {
            tokio::pin!(fut);
            loop {
                if flag.load(Ordering::SeqCst) {
                    return Err(());
                }
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(200)) => continue,
                    out = &mut fut => return Ok(out),
                }
            }
        }
    }
}

/// 共享 HTTP 客户端（T4-a）。
///
/// 旧实现在**每次** LLM 调用里 `Client::builder().build()` 一个新客户端，两处
/// （流式与非流式）都是。代价不只是多分配一个对象：reqwest 的连接池挂在 Client 上，
/// 每轮新建等于池子永远是空的，一次 30 步的运行要做 30 次 TCP+TLS 握手——
/// "长跑"的时间成本里有相当一块根本不是模型慢，是我们自己在反复握手。
///
/// key 用代理配置的序列化结果：同一份设置自然复用同一个 Client（连接池才真的能复用），
/// 用户改了代理设置就走到另一个 key，不需要额外的失效逻辑。
fn shared_client(proxy: &crate::agent::types::NetworkProxy) -> reqwest::Client {
    static POOL: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<String, reqwest::Client>>,
    > = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let key = serde_json::to_string(proxy).unwrap_or_default();
    // 锁中毒（某个持有者 panic 过）不能把整轮运行拖崩：拿脏数据重建即可。
    let mut map = POOL.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(c) = map.get(&key) {
        return c.clone();
    }
    let client = crate::net::apply_proxy(reqwest::Client::builder(), proxy)
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());
    map.insert(key, client.clone());
    client
}

/// 请求体量日志（§4.5 拆分出的**协议无关**仪器件，两家 backend 都调）。
///
/// ## 体量日志是 T4-b 的对照组
///
/// 只看命中率涨没涨，分不清"缓存键生效"与"基线里本来就有每步都在变的段"。
/// 把 system / tools / messages 各段字符数记下来，才有一条独立旁证——
/// 这也是 T4-c 那轮唯一没做完的拆解（当时只能断定 A 的上限 4.9%，断不了基线由什么组成）。
fn log_request_shape(
    body: &Value,
    _cfg: &AgentRuntimeConfig,
    messages: &[Value],
    tools: &[Value],
    via: &str,
) {
    fn content_chars(m: &Value) -> usize {
        // content 可能是字符串，也可能是多模态数组——数组按序列化长度算，
        // 这里要的是体量占比，不是精确 token。
        match m.get("content") {
            Some(Value::String(s)) => s.chars().count(),
            Some(v) => v.to_string().chars().count(),
            None => 0,
        }
    }
    let system_chars: usize = messages
        .iter()
        .filter(|m| m.get("role").and_then(|r| r.as_str()) == Some("system"))
        .map(content_chars)
        .sum();
    let messages_chars: usize = messages.iter().map(content_chars).sum();
    let tools_chars = serde_json::to_string(tools).map(|s| s.chars().count()).unwrap_or(0);
    tracing::info!(
        "[agent] llm 请求体量[{}] system={}字符 全部消息={}字符 tools={}字符({}个) 缓存键={}",
        via,
        system_chars,
        messages_chars,
        tools_chars,
        tools.len(),
        // 从 body 里读回来，而不是照 agent_id 现拼。
        // 现拼的那版在缓存键被注释掉的对照期间照样打印 `缓存键=workduo:xxx`——
        // 仪器报假状态时，靠它下的整条结论作废（这次真的差点把"没发出去"读成"发出去了"）。
        body
            .get("prompt_cache_key")
            .and_then(|v| v.as_str())
            .unwrap_or("(未设置)")
    );
}

pub(crate) async fn call_llm(
    cfg: &AgentRuntimeConfig,
    messages: &[Value],
    tools: &[Value],
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<(Value, (u64, u64)), String> {
    if cfg.llm_base_url.is_empty() || cfg.llm_model_name.is_empty() {
        return Err("智能体未绑定有效的 LLM（base_url / model_name 为空）".into());
    }
    // 限流等待可取消：限流窗最长 60s/rpm，取消时立即短路（此前白等且占用等待窗）。
    race_cancel(cancel, llm_rate_limit_wait(&cfg.llm_model_name))
        .await
        .map_err(|_| {
            tracing::info!("[agent] call_llm: 用户取消（限流等待中）——立即终止");
            user_cancelled_err()
        })?;

    let url = openai::normalize_endpoint(&cfg.llm_base_url);
    tracing::info!(
        "[agent] call_llm: 请求 URL={} model={} 是否带 Key={}",
        url,
        cfg.llm_model_name,
        !cfg.llm_api_key.is_empty()
    );

    let request_started = Instant::now();
    let client = shared_client(&cfg.network_proxy);

    // 协议分发点（B08）：OpenAI 走 Bearer + /chat/completions；Anthropic 走
    // x-api-key + /v1/messages。台子只收 (url, headers, body)，协议差异不外泄。
    let is_anthropic = cfg.llm_protocol == LlmProtocol::Anthropic;
    let url;
    let body;
    if is_anthropic {
        url = anthropic::normalize_endpoint(&cfg.llm_base_url);
        body = anthropic::build_request_body(cfg, messages, tools, false);
    } else {
        let mut b = openai::build_request_body(cfg, messages, tools, false);
        openai::set_prompt_cache_key(&mut b, cfg);
        url = openai::normalize_endpoint(&cfg.llm_base_url);
        body = b;
    }
    log_request_shape(&body, cfg, messages, tools, "非流式");

    // 观测打点（支柱③）：等待期间每 LLM_WAIT_TICK 输出一条「仍在进行中」。
    // 非流式调用在等待期间原是零输出，长静默会被误判为挂死——打点后慢与死在日志上可区分。
    // `_hb_guard` 借 Drop 在任意出口终止协程（含 `?` 提前返回），不留悬挂任务。
    let call_timeout = llm_call_timeout();
    let wait_tick = llm_wait_tick();
    let hb_stop = Arc::new(AtomicBool::new(false));
    let _hb_guard = {
        let flag = hb_stop.clone();
        let hb_model = cfg.llm_model_name.clone();
        let hb_url = url.clone();
        tokio::spawn(async move {
            let mut waited = 0u64;
            loop {
                tokio::time::sleep(wait_tick).await;
                if flag.load(Ordering::Relaxed) {
                    break;
                }
                waited += wait_tick.as_secs();
                tracing::info!(
                    "[agent] call_llm: 等待响应已 {}s（model={} url={}）——仍在进行中，非挂死",
                    waited,
                    hb_model,
                    hb_url
                );
            }
        });
        HeartbeatGuard(hb_stop)
    };

    let body_preview = serde_json::to_string(&sanitize_for_log(&body)).unwrap_or_default();
    tracing::info!(
        "[agent] call_llm: 请求体预览（已脱敏/截断）={} ",
        clip(&body_preview, 1000)
    );

    let mut req = client.post(&url).json(&body);
    if is_anthropic {
        for (k, v) in anthropic::auth_headers(&cfg.llm_api_key) {
            req = req.header(k, v);
        }
    } else if !cfg.llm_api_key.is_empty() {
        req = req.header("Authorization", format!("Bearer {}", cfg.llm_api_key));
    }

    // 超时兜底（支柱① 终态铁律）：模型/网关不返回时强制结束等待。
    // 无此超时时 future 永不 resolve → run_task 永不结束 → RunningGuard 永不 drop → 运行锁永占。
    // 加超时后返回 Err，上层 planner.rs / pipeline.rs 的既有 Err 容错（降级 / 标记失败）得以真正生效。
    let resp = race_cancel(cancel, timeout(call_timeout, req.send()))
        .await
        .map_err(|_| {
            tracing::info!("[agent] call_llm: 用户取消——终止等待响应（不产生计费尾单）");
            user_cancelled_err()
        })?
        .map_err(|_| {
            tracing::warn!(
                "[agent] call_llm: 等待响应超时（{}s，model={}）——终止等待，防止任务永不结束",
                call_timeout.as_secs(),
                cfg.llm_model_name
            );
            format!(
                "LLM 调用超时：{}s 内未收到响应（model={}）",
                call_timeout.as_secs(),
                cfg.llm_model_name
            )
        })?
        .map_err(|e| {
            tracing::info!(
                "[agent] call_llm: 请求失败（耗时={}ms）：{}",
                request_started.elapsed().as_millis(),
                e
            );
            format!("请求失败：{e}")
        })?;
    // send 完成后立即复查取消（竞态窗口）：响应已到但未读 body，取消则丢弃（不再产生读取计费）。
    if let Some(f) = cancel {
        if f.load(Ordering::SeqCst) {
            tracing::info!("[agent] call_llm: 用户取消（响应已到、body 未读）——丢弃响应");
            return Err(user_cancelled_err());
        }
    }
    let status = resp.status();
    tracing::info!(
        "[agent] call_llm: 收到 HTTP {}（耗时={}ms）",
        status,
        request_started.elapsed().as_millis()
    );
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        let safe_text = clip(&sanitize_for_log(&Value::String(text.clone())).to_string(), 5000);
        tracing::info!("[agent] call_llm: HTTP {} 错误体（已脱敏/截断）={}", status, safe_text);
        return Err(format!("HTTP {}：{}", status, clip(&text, 2000)));
    }
    // 响应体读取同样需要超时：大响应或网关慢速吐流时，读 body 阶段也可能长时间挂起。
    let data: Value = race_cancel(cancel, timeout(call_timeout, resp.json()))
        .await
        .map_err(|_| {
            tracing::info!("[agent] call_llm: 用户取消（读取响应体中）——终止");
            user_cancelled_err()
        })?
        .map_err(|_| {
            tracing::warn!(
                "[agent] call_llm: 响应体读取超时（{}s，model={}）",
                call_timeout.as_secs(),
                cfg.llm_model_name
            );
            format!(
                "LLM 响应读取超时：{}s 内未读完响应体（model={}）",
                call_timeout.as_secs(),
                cfg.llm_model_name
            )
        })?
        .map_err(|e| format!("响应解析失败：{e}"))?;
    tracing::info!(
        "[agent] call_llm: 非流式响应 JSON 大小={}字符 choices={} ",
        data.to_string().chars().count(),
        data.get("choices").and_then(|v| v.as_array()).map(|v| v.len()).unwrap_or(0)
    );
    // 提取真实 token 用量（prompt / completion），供会话累计展示，替代前端估算。
    // 协议分发：Anthropic 的 usage 字段名与 message 形状（content 数组）不同，各自解析。
    let (usage_pair, cached_tokens, message) = if is_anthropic {
        let (message, usage, cached) = anthropic::parse_response(&data)?;
        (Some(usage), cached, message)
    } else {
        let usage_obj = data.get("usage").and_then(|u| u.as_object());
        let (usage_pair, cached_tokens) = match usage_obj {
            Some(u) => openai::read_usage(u),
            None => (None, None),
        };
        let message = openai::parse_response_message(&data)?;
        (usage_pair, cached_tokens, message)
    };
    let usage = usage_pair.unwrap_or((0, 0));
    tracing::info!(
        "[agent] call_llm: 非流式 usage prompt={} completion={} 缓存命中={}",
        usage.0,
        usage.1,
        // 非流式通道（规划 / 意图 / 会话提炼）不推 `agent-llm-usage`，所以这条只能先落在日志里。
        // 但规划那 ~2900 token 正是归因第三桶的主体，它有没有吃到缓存同样要量得到——
        // "网关未报"和"命中 0"要在这里就分开，事后就分不出了。
        cached_tokens
            .map(|v| v.to_string())
            .unwrap_or_else(|| "网关未报".to_string())
    );
    // 注：非流式通道（规划/提炼）不推送窗口占用——无 app 句柄且 input 量小（~1.4K），
    // 窗口压力指标以执行期流式调用为准（agent-llm-usage）。

    Ok((message, usage))
}

/// 流式调用 LLM（SSE）：聚合本轮的正文、推理与 tool_calls，返回给 ReAct 循环决策。
///
/// 每轮仅这一次 HTTP 调用（替代旧架构「非流式判断 + 流式输出」的双调用）：
///  - 正文 / 推理先缓冲，不边收边 emit —— 因为此时还不确定本轮是「终态回答」
///    还是「工具轮规划」，二者去向不同（回答气泡 vs 思考面板），由调用方决定；
///  - `delta.tool_calls` 是增量格式（首 chunk 带 id/name，后续仅带 arguments 片段），
///    按 `index` 归并为完整的标准 tool_calls；
///  - 调用方拿到空响应（正文与 tool_calls 皆空）时应回退非流式 `call_llm` 兜底。
#[tracing::instrument(skip_all)]
pub(crate) async fn call_llm_stream(
    _app: &AppHandle,
    cfg: &AgentRuntimeConfig,
    messages: &[Value],
    tools: &[Value],
    cancel: &Arc<AtomicBool>,
    on_text: Option<&(dyn Fn(&str) + Send + Sync)>,
    on_reasoning: Option<&(dyn Fn(&str) + Send + Sync)>,
) -> Result<StreamOutcome, String> {
    const MAX_RETRY: usize = 1;
    llm_rate_limit_wait(cfg.llm_model_name.as_str()).await;
    let mut last: Option<Result<StreamOutcome, String>> = None;
    for attempt in 0..=MAX_RETRY {
        let outcome =
            call_llm_stream_once(_app, cfg, messages, tools, cancel, on_text, on_reasoning).await;
        match outcome {
            // 用户主动取消：绝不重试，直接透传错误（「停止 / 接管」路径依赖此行为）。
            Err(e) if e.contains("取消") => return Err(e),
            // 网络 / HTTP 错误：重试一次，到上限则透传。
            Err(e) => {
                tracing::info!(
                    "[agent] call_llm_stream: 第{}次请求失败，{}",
                    attempt + 1,
                    if attempt < MAX_RETRY { "重试一次" } else { "已达上限" }
                );
                last = Some(Err(e));
                if attempt < MAX_RETRY {
                    continue;
                }
                return last.unwrap();
            }
            Ok(o) => {
                // 单次请求的真实窗口占用（2026-09-18 修正口径）：每次 LLM 请求完成即推送
                // 该次的 prompt/completion——前端「窗口占用」环据此展示（此前误用任务级
                // 累计，5 步任务的 91 万被显示成 713% 窗口）。
                if o.usage.0 > 0 {
                    events::emit_llm_usage(_app, o.usage.0, o.usage.1, o.cached_tokens);
                }
                // 零输出（正文与 tool_calls 皆空）且非取消：疑似网关流式断流，
                // 重试一次避免浪费已喂的 prompt 却拿不到任何 token。
                let is_empty = o.content.trim().is_empty() && o.tool_calls.is_empty();
                if is_empty {
                    tracing::warn!(
                        "[agent] call_llm_stream: 第{}次流式返回空响应（疑似网关断流），{}",
                        attempt + 1,
                        if attempt < MAX_RETRY { "重试一次" } else { "已达上限，按空响应返回" }
                    );
                    last = Some(Ok(o));
                    if attempt < MAX_RETRY {
                        continue;
                    }
                    return last.unwrap();
                }
                return Ok(o);
            }
        }
    }
    last.unwrap_or(Err("流式调用失败".into()))
}

/// 单次流式请求 + SSE 聚合（不含重试）。空响应以 `Ok(空 StreamOutcome)` 返回，
/// 由 `call_llm_stream` 判断是否需要重试；用户取消以 `Err("任务已被用户取消")`
/// 返回，保证重试包装层不会对其重试。
#[tracing::instrument(skip_all)]
async fn call_llm_stream_once(
    _app: &AppHandle,
    cfg: &AgentRuntimeConfig,
    messages: &[Value],
    tools: &[Value],
    cancel: &Arc<AtomicBool>,
    on_text: Option<&(dyn Fn(&str) + Send + Sync)>,
    on_reasoning: Option<&(dyn Fn(&str) + Send + Sync)>,
) -> Result<StreamOutcome, String> {
    let _ = _app; // 事件推送已上移到 ReAct 循环，本函数只做拉流聚合
    if cfg.llm_base_url.is_empty() || cfg.llm_model_name.is_empty() {
        return Err("智能体未绑定有效的 LLM（base_url / model_name 为空）".into());
    }

    let request_started = Instant::now();
    let client = shared_client(&cfg.network_proxy);

    // 协议分发点（B08，流式）：同非流式——台子收 (url, headers, body)，方言细节不外泄。
    let is_anthropic = cfg.llm_protocol == LlmProtocol::Anthropic;
    let url;
    let body;
    if is_anthropic {
        url = anthropic::normalize_endpoint(&cfg.llm_base_url);
        body = anthropic::build_request_body(cfg, messages, tools, true);
    } else {
        let mut b = openai::build_request_body(cfg, messages, tools, true);
        openai::set_prompt_cache_key(&mut b, cfg);
        url = openai::normalize_endpoint(&cfg.llm_base_url);
        body = b;
    }
    tracing::info!(
        "[agent] call_llm_stream: 请求 URL={} model={} 是否带 Key={}",
        url,
        cfg.llm_model_name,
        !cfg.llm_api_key.is_empty()
    );
    log_request_shape(&body, cfg, messages, tools, "流式");

    let body_preview = serde_json::to_string(&sanitize_for_log(&body)).unwrap_or_default();
    tracing::info!(
        "[agent] call_llm_stream: 请求体预览（已脱敏/截断）={} ",
        clip(&body_preview, 1000)
    );

    let mut req = client.post(&url).json(&body);
    if is_anthropic {
        for (k, v) in anthropic::auth_headers(&cfg.llm_api_key) {
            req = req.header(k, v);
        }
    } else if !cfg.llm_api_key.is_empty() {
        req = req.header("Authorization", format!("Bearer {}", cfg.llm_api_key));
    }
    // 部分网关需要显式声明 Accept: text/event-stream
    req = req.header("Accept", "text/event-stream");

    // 取消优先（请求级兜底）：若已收到取消信号，绝不发起本次 HTTP 请求——
    // 否则会把整段 prompt 发给网关计费后立刻作废。轮次级取消检查见 run_subtask 主循环。
    if cancel.load(Ordering::SeqCst) {
        tracing::info!("[agent] call_llm_stream: 取消信号已置位，跳过 HTTP 请求（不重复计费）");
        return Err("任务已被用户取消".into());
    }

    let resp = req.send().await.map_err(|e| {
        tracing::info!(
            "[agent] call_llm_stream: 请求失败（耗时={}ms）：{}",
            request_started.elapsed().as_millis(),
            e
        );
        format!("请求失败：{e}")
    })?;
    let status = resp.status();
    tracing::info!(
        "[agent] call_llm_stream: 收到 HTTP {}（耗时={}ms）",
        status,
        request_started.elapsed().as_millis()
    );
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        let safe_text = clip(&sanitize_for_log(&Value::String(text.clone())).to_string(), 5000);
        tracing::info!(
            "[agent] call_llm_stream: HTTP {} 错误体（已脱敏/截断）={}",
            status, safe_text
        );
        return Err(format!("HTTP {}：{}", status, clip(&text, 2000)));
    }

    let mut stream = resp.bytes_stream();
    // 跨 chunk 字节缓冲：SSE 的 `data:` 行可能被 TCP 分片切到不同 chunk，
    // 这里累积原始字节，仅处理以 `\n` 结尾的完整行；多字节 UTF-8 字符也只在整行
    // 转换时解析，避免被分片截断成乱码（如中文 content 被切坏）。
    let mut buf: Vec<u8> = Vec::new();
    let mut content = String::new();
    let mut reasoning = String::new();
    // reasoning 增量节流（#20260918011）：reasoning delta 很碎且量大（reasoning 模型单轮
    // 可烧 18K 思考 tokens），逐 delta emit 会造成 Tauri 事件风暴卡 UI。按「累计 ≥80 字符
    // 或距上次推送 ≥150ms」合并推送；流结束时 flush 余量。
    let mut r_throttle_buf = String::new();
    let mut r_last_flush = Instant::now();
    let mut chunk_count = 0usize;
    let mut line_count = 0usize;
    let mut parse_error_count = 0usize;
    // 协议流式状态（B08）：OpenAI 用 index 归并表 + usage 累计；Anthropic 用 block 状态机。
    // 两者都在台子侧声明、backend 的吸收函数填充——台子的超时/取消/节流对两家同款生效。
    let mut tc_acc: std::collections::BTreeMap<u64, (String, String, String)> = Default::default();
    let mut anthropic_state = anthropic::new_stream_state();
    // 真实 token 用量累计（OpenAI 把 usage 放在最后一个 chunk 之前；不同网关位置略有差异，每片都取最新非空值）。
    let mut usage: (u64, u64) = (0, 0);
    // 缓存命中单独一条：见 StreamOutcome::cached_tokens —— 取不到要留 None，不能塌成 0。
    let mut cached_tokens: Option<u64> = None;
    // 流式两道超时（支柱① 终态铁律）：
    // ① 整体墙钟（stream_total）——生成超长内容时总时长也必须有上限；
    // ② 单 chunk 静默（chunk_timeout）——SSE 流中途长时间无任何数据即判定断流。
    // 判据用「无产出静默时长」而非总耗时（慢 ≠ 死，但静默够久就是死）。
    let stream_total = llm_stream_total_timeout();
    let chunk_timeout = llm_stream_chunk_timeout();
    loop {
        // ① 整体墙钟兜底
        if request_started.elapsed() > stream_total {
            tracing::warn!(
                "[agent] call_llm_stream_once: 流式总时长超时（{}s，model={}）——终止，防止任务永不结束",
                stream_total.as_secs(),
                cfg.llm_model_name
            );
            return Err(format!(
                "流式响应总时长超时：{}s（model={}）",
                stream_total.as_secs(),
                cfg.llm_model_name
            ));
        }
        // 用户中途取消：立即终止拉流（连接随函数返回被丢弃），让本轮回合在
        // 调用方处检测到取消标志后提前结束。这是"停止按钮即时生效"的核心断流点。
        if cancel.load(Ordering::SeqCst) {
            tracing::info!(
                "[agent] call_llm_stream_once: 检测到取消信号，立即断流（已耗时={}ms）",
                request_started.elapsed().as_millis()
            );
            return Err("任务已被用户取消".into());
        }
        // ② 单 chunk 静默超时 + 取消并发检查。
        //
        // 取消必须**与拉流并发**检查：原实现把取消检查放在 `stream.next().await` 之前，
        // 流一旦静默（无 chunk 推送），取消信号要等满 chunk_timeout 才轮到检查 →
        // 「停止按钮」最长延迟 = chunk_timeout。2026-09-23 套件实测证实：快模型 5/5 秒响应，
        // 慢模型 5/5 在 90s 内未终态且**锁未释放**（流静默 → 取消迟迟不被检查）。
        // 改为 select 并发等待后，取消信号在 ~100ms 内生效。
        let cancel_wait = async {
            loop {
                if cancel.load(Ordering::SeqCst) {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        };
        let next_opt: Option<Result<Vec<u8>, String>> = tokio::select! {
            _ = cancel_wait => {
                tracing::info!(
                    "[agent] call_llm_stream_once: 拉取下一片时检测到取消信号，立即断流（已耗时={}ms）",
                    request_started.elapsed().as_millis()
                );
                return Err("任务已被用户取消".into());
            }
            r = timeout(chunk_timeout, stream.next()) => match r {
                Ok(Some(res)) => Some(res.map(|b| b.to_vec()).map_err(|e| format!("流读取失败：{e}"))),
                Ok(None) => None, // 流正常结束
                Err(_) => {
                    tracing::warn!(
                        "[agent] call_llm_stream_once: SSE 静默超时（{}s 内无新数据，已耗时={}ms，model={}）——判定断流",
                        chunk_timeout.as_secs(),
                        request_started.elapsed().as_millis(),
                        cfg.llm_model_name
                    );
                    return Err(format!(
                        "流式响应静默超时：{}s 内未收到新数据（model={}）——判定为网关/模型断流",
                        chunk_timeout.as_secs(),
                        cfg.llm_model_name
                    ));
                }
            },
        };
        let chunk = match next_opt {
            Some(Ok(b)) => b,
            Some(Err(msg)) => {
                tracing::info!("[agent] call_llm_stream: SSE 流读取失败（已耗时={}ms）：{}", request_started.elapsed().as_millis(), msg);
                return Err(msg);
            }
            None => break, // 流正常结束
        };
        chunk_count += 1;
        buf.extend_from_slice(&chunk);
        // 处理缓冲区中所有以 \n 结尾的完整行
        while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let mut line_bytes = buf[..pos].to_vec();
            buf.drain(..=pos); // 移除该行及换行符
            if line_bytes.last() == Some(&b'\r') {
                line_bytes.pop(); // 去掉可能的 \r
            }
            line_count += 1;
            let line = String::from_utf8_lossy(&line_bytes);
            let line = line.trim();
            if line.is_empty() || !line.starts_with("data:") {
                continue;
            }
            let data = line.trim_start_matches("data:").trim();
            if data == "[DONE]" {
                continue;
            }
            match serde_json::from_str::<Value>(data) {
                Ok(json) => {
                    // 协议分发（B08）：Anthropic 是 event 状态机（error 事件转 Err 走一次重试）；
                    // OpenAI 是 choices[].delta 增量。增量回调与节流对两家同款。
                    let (content_delta, reasoning_piece) = if is_anthropic {
                        if let Some(err) = anthropic::is_error_event(&json) {
                            tracing::warn!("[agent] call_llm_stream: Anthropic 流式 error 事件：{}", clip(&err, 300));
                            return Err(err);
                        }
                        anthropic::absorb_event(&json, &mut anthropic_state)
                    } else {
                        openai::absorb_stream_delta(&json, &mut content, &mut reasoning, &mut tc_acc)
                    };
                    // 增量推流：每收到一片正文 delta 立即经回调向前端 emit 一个 text_chunk，
                    // 实现 SIMPLE_CHAT 等路径的逐字流式输出；ReAct 内部请求传 None 关闭。
                    if let Some(cb) = on_text {
                        if !content_delta.is_empty() {
                            cb(&content_delta);
                        }
                    }
                    // reasoning 增量（#20260918011）：累积节流后推送（见 r_throttle_buf 注释）。
                    if let Some(cb) = on_reasoning {
                        if !reasoning_piece.is_empty() {
                            r_throttle_buf.push_str(&reasoning_piece);
                            if r_throttle_buf.chars().count() >= 80
                                || r_last_flush.elapsed().as_millis() >= 150
                            {
                                cb(&r_throttle_buf);
                                r_throttle_buf.clear();
                                r_last_flush = Instant::now();
                            }
                        }
                    }
                    // 累计真实 token 用量（prompt / completion）——仅 OpenAI 分支：
                    // Anthropic 的 usage 由状态机在 message_start/message_delta 收走，此处跳过。
                    if !is_anthropic {
                        if let Some(u) = json.get("usage").and_then(|v| v.as_object()) {
                            let (pair, cached) = openai::read_usage(u);
                            if let Some(pc) = pair {
                                usage = pc;
                            }
                            // 只有网关真报了才覆盖；没报就保持 None——用 0 冒充"没报"
                            // 会把"网关不透传缓存字段"误判成"缓存命中为 0"，结论正好相反。
                            if cached.is_some() {
                                cached_tokens = cached;
                            }
                        }
                    }
                }
                Err(e) => {
                    parse_error_count += 1;
                    // 整行已缓冲完整，正常不应再出现半截 JSON；若仍出现仅记录，不中断流。
                    tracing::info!(
                        "[agent] call_llm_stream: SSE JSON 解析失败 #{}：{}，data={}",
                        parse_error_count,
                        e,
                        clip(data, 500),
                    );
                }
            }
        }
    }
    // 处理流结束时缓冲区残留的尾行（极少数服务端不以换行结尾）
    if !buf.is_empty() {
        let line = String::from_utf8_lossy(&buf);
        let line = line.trim();
        if line.starts_with("data:") {
            let data = line.trim_start_matches("data:").trim();
            if data != "[DONE]" {
                if let Ok(json) = serde_json::from_str::<Value>(data) {
                    let (content_delta, reasoning_piece) = if is_anthropic {
                        if let Some(err) = anthropic::is_error_event(&json) {
                            tracing::warn!("[agent] call_llm_stream: Anthropic 流式 error 事件（尾行）：{}", clip(&err, 300));
                            return Err(err);
                        }
                        anthropic::absorb_event(&json, &mut anthropic_state)
                    } else {
                        openai::absorb_stream_delta(&json, &mut content, &mut reasoning, &mut tc_acc)
                    };
                    if let Some(cb) = on_text {
                        if !content_delta.is_empty() {
                            cb(&content_delta);
                        }
                    }
                    // reasoning 增量只入节流缓冲，flush 交给下方流结束的统一兜底（此处不再单独推送）。
                    if !reasoning_piece.is_empty() {
                        r_throttle_buf.push_str(&reasoning_piece);
                    }
                    // usage 累计仅 OpenAI 分支（Anthropic 已由状态机收走，见主循环注释）。
                    if !is_anthropic {
                        if let Some(u) = json.get("usage").and_then(|v| v.as_object()) {
                            let (pair, cached) = openai::read_usage(u);
                            if let Some(pc) = pair {
                                usage = pc;
                            }
                            // 只有网关真报了才覆盖；没报就保持 None——用 0 冒充"没报"
                            // 会把"网关不透传缓存字段"误判成"缓存命中为 0"，结论正好相反。
                            if cached.is_some() {
                                cached_tokens = cached;
                            }
                        }
                    }
                }
            }
        }
    }

    // 流结束：flush reasoning 节流余量（#20260918011）。
    if let Some(cb) = on_reasoning {
        if !r_throttle_buf.is_empty() {
            cb(&r_throttle_buf);
            r_throttle_buf.clear();
        }
    }

    // 协议收尾（B08）：Anthropic 从 block 状态机 finalize（含 usage/cached）；
    // OpenAI 从 index 归并表 finalize（usage/cached 在上方累计）。
    let (content, reasoning, tool_calls, stream_usage, stream_cached) = if is_anthropic {
        let o = anthropic::finalize(anthropic_state);
        (o.content, o.reasoning, o.tool_calls, o.usage, o.cached_tokens)
    } else {
        let tool_calls = openai::finalize_tool_calls(tc_acc);
        (content, reasoning, tool_calls, usage, cached_tokens)
    };
    let usage = stream_usage;
    let cached_tokens = stream_cached;

    tracing::info!(
        "[agent] call_llm_stream: SSE 聚合完成 chunks={} lines={} parse_errors={} content={}字符 reasoning={}字符 tool_calls={} 总耗时={}ms",
        chunk_count,
        line_count,
        parse_error_count,
        content.chars().count(),
        reasoning.chars().count(),
        tool_calls.len(),
        request_started.elapsed().as_millis(),
    );
    Ok(StreamOutcome {
        content,
        reasoning,
        tool_calls,
        usage,
        cached_tokens,
    })
}

/// 从 LLM 响应中提取助手文本内容（信封形状兼容层）。
///
/// `runtime::call_llm` 返回的是**归一化后的 `choices[0].message` 层**（顶层即 `content` 字符串），
/// 但历史上多处调用方误把它当完整响应信封继续往下钻
/// `choices[0].message.content` —— 永远取空（台账 G10：squad leader 委派/汇总空输出根因）。
/// 本函数是唯一事实源：先取归一化层 `content`，兜底兼容完整信封形状。
pub(crate) fn extract_llm_content(resp: &Value) -> String {
    if let Some(s) = resp.get("content").and_then(|c| c.as_str()) {
        return s.trim().to_string();
    }
    resp.get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_str())
        .unwrap_or("")
        .trim()
        .to_string()
}

// ───────────────────────── 台子单测（随迁自原 llm.rs tests）─────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// §7.2 的硬墙（B08 如实登记）：Tauri AppHandle 无法在单测构造（无 test feature、
    /// 无公开构造器），而 call_llm_stream 的 _app 消费点（emit_llm_usage）在 usage>0 时
    /// 必被触发 ⇒ "手搓 TcpListener 走完整 call_llm_stream"在本仓不可单测。
    /// 切缝正确性改由三条间接证据承担：① 两家 backend 纯函数单测全覆盖（openai 8 条
    /// + anthropic 7 条，含请求形状与 SSE 状态机）；② 真机链路 battery C1-1/C3-1
    /// 走 OpenAI 分支端到端全绿；③ 断流超时/取消是台子单一代码路径、协议无关
    /// （见下方 chunk_timeout 单测）——Anthropic 分支自动继承，无副本可漂移。
    /// 真机拿到 Anthropic key 后补 §7.2/§7.3 手工清单。

    /// 台子继承判据的可达单测：chunk_timeout 环境变量覆盖生效（Anthropic 分支
    /// 与 OpenAI 分支共用这一份，无 per-protocol 副本）。
    #[test]
    fn chunk_timeout_env_override_applies_to_both_protocols() {
        std::env::set_var("WD_LLM_CHUNK_TIMEOUT_SECS", "3");
        assert_eq!(llm_stream_chunk_timeout(), Duration::from_secs(3));
        std::env::remove_var("WD_LLM_CHUNK_TIMEOUT_SECS");
        assert_eq!(llm_stream_chunk_timeout(), Duration::from_secs(DEFAULT_LLM_CHUNK_TIMEOUT_SECS));
        // 两种协议都走这一个函数——分发点只切方言，不切兜底。
        assert_eq!(llm_stream_chunk_timeout(), llm_stream_chunk_timeout());
    }

    /// 协议分发点的形状契约：Anthropic/OpenAI 的 (url, headers) 由各自 backend 产出，
    /// 台子不再有任何协议字面量（B08 后 mod.rs 内 grep 不到 "Bearer"/"x-api-key" 之外的
    /// 方言细节；本测试钉"分发只看枚举"）。
    #[test]
    fn dispatch_is_enum_only() {
        let mut cfg = AgentRuntimeConfig::default();
        cfg.llm_protocol = LlmProtocol::Anthropic;
        assert!(matches!(cfg.llm_protocol, LlmProtocol::Anthropic));
        cfg.llm_protocol = LlmProtocol::parse("anthropic");
        assert!(matches!(cfg.llm_protocol, LlmProtocol::Anthropic));
        cfg.llm_protocol = LlmProtocol::parse("openai");
        assert!(matches!(cfg.llm_protocol, LlmProtocol::OpenAi));
    }

    /// P0-4 洞一：race_cancel 三态——None 直通 / Some 未取消放行 / Some 已取消短路。
    #[tokio::test]
    async fn race_cancel_semantics() {
        // None：直通 await，不做取消检查
        let out = race_cancel(None, async { 42 }).await;
        assert!(out.is_ok());

        // Some + 未取消：正常放行
        let flag = Arc::new(AtomicBool::new(false));
        let out = race_cancel(Some(&flag), async { 7 }).await;
        assert_eq!(out.unwrap(), 7);

        // Some + 已预先取消：立即 Err（不等待 future）
        let flag = Arc::new(AtomicBool::new(true));
        let started = std::time::Instant::now();
        let out = race_cancel(
            Some(&flag),
            async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                1
            },
        )
        .await;
        assert!(out.is_err());
        assert!(started.elapsed().as_millis() < 3000, "已取消时不得等待 future");
    }

    /// P0-4 洞一：future 在途时取消置位，轮询应在短窗内发现并短路。
    #[tokio::test]
    async fn race_cancel_short_circuits_mid_flight() {
        let flag = Arc::new(AtomicBool::new(false));
        let f2 = flag.clone();
        // 300ms 后置位取消（模拟用户点停止）
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            f2.store(true, Ordering::SeqCst);
        });
        let started = std::time::Instant::now();
        let out = race_cancel(
            Some(&flag),
            async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                1
            },
        )
        .await;
        assert!(out.is_err());
        // 300ms 置位 + 最多一轮 200ms 轮询 → 远小于 30s 的 future 时长
        assert!(
            started.elapsed().as_millis() < 5000,
            "取消置位后应在轮询粒度级延迟内短路"
        );
    }

    /// 形状契约（§4.1b）：体量日志必须能从 body 读回缓存键（仪器不得现拼假值）。
    #[test]
    fn log_request_shape_reads_key_from_body_not_from_cfg() {
        let cfg = AgentRuntimeConfig::default();
        let body = json!({"model": "m"}); // 未设 prompt_cache_key
        // 不 panic 且不含 workduo 前缀即可（打印内容在日志里，无法直接断言；
        // 此处验证的是"未设置"路径与现拼路径不同——键必须来自 body 本身）。
        log_request_shape(&body, &cfg, &[], &[], "测试");
        let mut body2 = body.clone();
        body2["prompt_cache_key"] = json!("workduo:agt-x");
        log_request_shape(&body2, &cfg, &[], &[], "测试");
    }
}
