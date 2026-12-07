//! Anthropic Messages 协议翻译员（B08 阶段二，方案 §4.3 全表）。
//!
//! 职责边界同 openai.rs：只做协议翻译的纯函数；HTTP 发送、双超时、取消并发、
//! 心跳、重试、限流全部由台子（mod.rs）持有——本文件里出现这些即为设计违例。
//!
//! 真机验证状态：**fixture 档**（真机 Anthropic key 未到手，§7.3 手工清单待验）；
//! DeepSeek 兼容层 `https://api.deepseek.com/anthropic` 的真实支持度同样待验，
//! 不得凭文档判定通过。

use serde_json::{json, Value};

use super::protocol::StreamOutcome;
use crate::agent::types::AgentRuntimeConfig;
use crate::agent::engine::runtime::extract_message_text;

/// 端点规整（§4.3A 算法，不靠举例）：去尾部 `/`；已以 `/v1/messages` 结尾 → 原样；
/// 以 `/v1` 结尾 → 补 `/messages`；其余 → 补 `/v1/messages`。
/// 覆盖：api.anthropic.com、…/v1、…/v1/messages、api.deepseek.com/anthropic、…/anthropic/v1。
pub(super) fn normalize_endpoint(base: &str) -> String {
    let trimmed = base.trim_end_matches('/');
    if trimmed.ends_with("/v1/messages") {
        trimmed.to_string()
    } else if trimmed.ends_with("/v1") {
        format!("{trimmed}/messages")
    } else {
        format!("{trimmed}/v1/messages")
    }
}

/// 认证与协议头（§4.3A）：`x-api-key` + `anthropic-version`。
/// 与 OpenAI 的 Bearer 不同，返回的是 (header 名, 值) 列表，由台子逐一挂。
pub(super) fn auth_headers(api_key: &str) -> Vec<(String, String)> {
    let mut h = vec![("anthropic-version".to_string(), "2023-06-01".to_string())];
    if !api_key.is_empty() {
        h.push(("x-api-key".to_string(), api_key.to_string()));
    }
    h
}

/// Anthropic 请求体构造（§4.3A）。OpenAI 的 messages 数组 → Anthropic 形态：
/// system 提取合并到顶层；tool_calls ↔ tool_use；tool 结果合并进单条 user。
///
/// thinking 硬约束（§4.3D）：带工具轮（tools 非空）强制不带 thinking 参数
/// （签名回传未实现，官方端点对缺签名的 thinking 历史回传 400）并 info 点名。
pub(super) fn build_request_body(
    cfg: &AgentRuntimeConfig,
    messages: &[Value],
    tools: &[Value],
    stream: bool,
) -> Value {
    let has_tools = !tools.is_empty();
    let mut body = json!({
        "model": cfg.llm_model_name,
        "messages": convert_messages(messages),
    });
    if stream {
        body["stream"] = json!(true);
    }

    // max_tokens 必填（Anthropic 硬要求）：取参数副本的 maxTokens（经同规则投递），
    // 缺省兜底 4096 并 warn 点名。
    let max_tokens = cfg
        .llm_config
        .get("maxTokens")
        .and_then(|v| v.as_u64())
        .unwrap_or_else(|| {
            tracing::warn!(
                "[agent] anthropic: llm_config 无 maxTokens，max_tokens 兜底 4096（官方必填）model={}",
                cfg.llm_model_name
            );
            4096
        });
    body["max_tokens"] = json!(max_tokens);

    // system 提取合并（§4.3A）：全部 system 消息按序 "\n\n" 合并；合并后为空则不发该字段
    // （空串会被官方端点拒绝）。
    let system_text = messages
        .iter()
        .filter(|m| m.get("role").and_then(|r| r.as_str()) == Some("system"))
        .map(|m| extract_message_text(m.get("content")))
        .collect::<Vec<_>>()
        .join("\n\n");
    if !system_text.trim().is_empty() {
        body["system"] = json!(system_text);
    }

    // 参数投递（§4.3A）：temperature / top_p 原样；stop → stop_sequences；
    // top_k 支持；frequency_penalty / presence_penalty Anthropic 不支持 → 丢弃 + warn
    //（UI 侧 §5.4 会置灰，这里兜底防旧配置静默无效——"设了等于没设"的错误别重演）。
    if let Some(t) = cfg.llm_config.get("temperature").filter(|v| v.is_number()) {
        body["temperature"] = t.clone();
    }
    if let Some(t) = cfg.llm_config.get("topP").filter(|v| v.is_number()) {
        body["top_p"] = t.clone();
    }
    if let Some(t) = cfg.llm_config.get("topK").filter(|v| v.is_number()) {
        body["top_k"] = t.clone();
    }
    if cfg.llm_config.get("frequencyPenalty").is_some() {
        tracing::warn!("[agent] anthropic: frequency_penalty 不受支持，已丢弃");
    }
    if cfg.llm_config.get("presencePenalty").is_some() {
        tracing::warn!("[agent] anthropic: presence_penalty 不受支持，已丢弃");
    }
    let stops: Vec<String> = cfg
        .llm_config
        .get("stop")
        .and_then(|v| v.as_str())
        .map(|s| {
            s.split(',')
                .map(str::trim)
                .filter(|x| !x.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    if !stops.is_empty() {
        body["stop_sequences"] = json!(stops);
    }

    // 工具定义转换（§4.3A）：{type,function:{name,description,parameters}} →
    // {name, description, input_schema}。
    if has_tools {
        let converted: Vec<Value> = tools
            .iter()
            .filter_map(|t| {
                let f = t.get("function")?;
                let mut out = json!({
                    "name": f.get("name")?,
                    "input_schema": f.get("parameters").cloned().unwrap_or(json!({"type":"object"})),
                });
                if let Some(d) = f.get("description") {
                    out["description"] = d.clone();
                }
                Some(out)
            })
            .collect();
        if !converted.is_empty() {
            body["tools"] = json!(converted);
            body["tool_choice"] = json!({"type": "auto"});
        }
        // thinking 硬约束（§4.3D 阶段二）：带工具轮强制关闭扩展思考。
        if cfg.llm_config.get("reasoning").is_some() {
            tracing::info!(
                "[agent] anthropic: 本轮带工具，已关闭扩展思考（thinking 签名回传未实现）model={}",
                cfg.llm_model_name
            );
        }
    } else if let Some(true) = cfg.llm_config.get("reasoning").and_then(|v| v.as_bool()) {
        // 无工具轮且用户开了 reasoning：缺省 budget_tokens = min(max_tokens - 1, 4096)，
        // 不足 1024 则整段关闭并 warn（§4.3D 附带约束）。
        let budget = (max_tokens.saturating_sub(1)).min(4096);
        if budget >= 1024 {
            body["thinking"] = json!({"type": "enabled", "budget_tokens": budget});
        } else {
            tracing::warn!(
                "[agent] anthropic: budget_tokens={} 不足下限 1024，thinking 整段关闭（max_tokens={})",
                budget,
                max_tokens
            );
        }
    }

    body
}

/// OpenAI messages 数组 → Anthropic messages 数组（§4.3A 中段）。
/// system 已由 build_request_body 提走，此处跳过；assistant.tool_calls →
/// content 数组内的 tool_use 块；role:"tool" 结果按 tool_use_id 分组合并进
/// **同一条 user 消息**（pipeline 一轮并行多工具是常态）。
fn convert_messages(messages: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    // tool_use_id -> user 消息在 out 里的 index（同一 assistant 轮的 N 个结果合并进一条 user）
    let mut pending_tool_results: Vec<Value> = Vec::new();

    let flush_tool_results = |out: &mut Vec<Value>, pending: &mut Vec<Value>| {
        if !pending.is_empty() {
            out.push(json!({"role": "user", "content": pending.drain(..).collect::<Vec<_>>()}));
        }
    };

    for m in messages {
        let role = m.get("role").and_then(|r| r.as_str()).unwrap_or("");
        match role {
            "system" => continue, // 已提取到顶层 system
            "tool" => {
                // {role:"tool", tool_call_id, content} → {type:"tool_result", tool_use_id, content:[text]}
                let text = extract_message_text(m.get("content"));
                let call_id = m.get("tool_call_id").and_then(|v| v.as_str()).unwrap_or("");
                pending_tool_results.push(json!({
                    "type": "tool_result",
                    "tool_use_id": call_id,
                    "content": [{"type": "text", "text": text}],
                }));
            }
            "assistant" => {
                flush_tool_results(&mut out, &mut pending_tool_results);
                let mut content: Vec<Value> = Vec::new();
                if let Some(t) = m.get("content").and_then(|c| c.as_str()) {
                    if !t.is_empty() {
                        content.push(json!({"type": "text", "text": t}));
                    }
                } else if let Some(t) = m.get("content") {
                    // 多模态数组形态：抽 text 块
                    let text = extract_message_text(Some(t));
                    if !text.is_empty() {
                        content.push(json!({"type": "text", "text": text}));
                    }
                }
                if let Some(tcs) = m.get("tool_calls").and_then(|v| v.as_array()) {
                    for tc in tcs {
                        let f = tc.get("function");
                        let name = f.and_then(|f| f.get("name")).and_then(|v| v.as_str()).unwrap_or("");
                        let args_raw = f
                            .and_then(|f| f.get("arguments"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("{}");
                        // arguments JSON.parse 为 input；失败保留原文本 + warn（§4.3A）
                        let input: Value = serde_json::from_str(args_raw).unwrap_or_else(|e| {
                            tracing::warn!(
                                "[agent] anthropic: tool_use arguments 非法 JSON（{}），原样保留为文本 name={}",
                                e,
                                name
                            );
                            json!({"_raw_arguments": args_raw})
                        });
                        content.push(json!({
                            "type": "tool_use",
                            "id": tc.get("id").and_then(|v| v.as_str()).unwrap_or(""),
                            "name": name,
                            "input": input,
                        }));
                    }
                }
                if content.is_empty() {
                    // assistant 空消息官方会拒；保底一个空 text 块
                    content.push(json!({"type": "text", "text": ""}));
                }
                out.push(json!({"role": "assistant", "content": content}));
            }
            _ => {
                // user（及未知 role 的保底）
                flush_tool_results(&mut out, &mut pending_tool_results);
                let text = extract_message_text(m.get("content"));
                out.push(json!({"role": "user", "content": [{"type": "text", "text": text}]}));
            }
        }
    }
    flush_tool_results(&mut out, &mut pending_tool_results);
    out
}

/// 非流式响应解析（§4.3B）：content 数组 text 拼接 → content、thinking 拼接 → reasoning、
/// tool_use → 标准 OpenAI tool_calls（保证 tool_round 零改动）；usage.input/output_tokens，
/// cache_read_input_tokens → cached_tokens（保持 Option 语义：未开 cache_control 时缺失 → None）。
pub(super) fn parse_response(data: &Value) -> Result<(Value, (u64, u64), Option<u64>), String> {
    let content_arr = data
        .get("content")
        .and_then(|c| c.as_array())
        .ok_or_else(|| "Anthropic 响应缺少 content 数组".to_string())?;

    let mut text = String::new();
    let mut thinking = String::new();
    let mut tool_calls: Vec<Value> = Vec::new();
    for block in content_arr {
        match block.get("type").and_then(|t| t.as_str()) {
            Some("text") => {
                if let Some(t) = block.get("text").and_then(|v| v.as_str()) {
                    text.push_str(t);
                }
            }
            Some("thinking") => {
                if let Some(t) = block.get("thinking").and_then(|v| v.as_str()) {
                    thinking.push_str(t);
                }
            }
            Some("tool_use") => {
                // arguments = JSON.stringify(input)（§4.3B：转标准 OpenAI 形状）
                tool_calls.push(json!({
                    "id": block.get("id").and_then(|v| v.as_str()).unwrap_or(""),
                    "type": "function",
                    "function": {
                        "name": block.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                        "arguments": block.get("input").map(|i| i.to_string()).unwrap_or_else(|| "{}".into()),
                    }
                }));
            }
            _ => {}
        }
    }

    // 归一化 message（§4.1b.1）：content 必须是 string；reasoning 字段放
    // reasoning_content（与 OpenAI 侧的回填语义一致，下游 extract/parse 按同名读）。
    let mut message = json!({
        "content": text,
        "tool_calls": tool_calls,
    });
    if !thinking.is_empty() {
        message["reasoning_content"] = json!(thinking);
    }

    let usage = data.get("usage");
    let pair = match (
        usage.and_then(|u| u.get("input_tokens")).and_then(|v| v.as_u64()),
        usage.and_then(|u| u.get("output_tokens")).and_then(|v| v.as_u64()),
    ) {
        (Some(i), Some(o)) => (i, o),
        _ => (0, 0),
    };
    // 保持 Option 语义（§4.3B）：未开 cache_control 时字段缺失 → None，不得塌成 0。
    let cached = usage
        .and_then(|u| u.get("cache_read_input_tokens"))
        .and_then(|v| v.as_u64());

    Ok((message, pair, cached))
}

/// 流式聚合状态（§4.3C block 状态机）。
#[derive(Default)]
pub(super) struct StreamState {
    content: String,
    reasoning: String,
    /// tool_use 块：index -> (id, name, partial_json 累积)
    tool_blocks: std::collections::BTreeMap<u64, (String, String, String)>,
    usage_in: u64,
    usage_out: u64,
    /// cache_read_input_tokens：None = 网关没报（未开 cache_control），不得塌成 0。
    cached: Option<u64>,
}

pub(super) fn new_stream_state() -> StreamState {
    StreamState::default()
}

/// 吸收一个 Anthropic SSE 事件（§4.3C 状态机）。返回 (content_delta, reasoning_delta)，
/// 由台子走既有的 on_text / 80字/150ms reasoning 节流回调——本函数不认识事件名、不 emit。
pub(super) fn absorb_event(json: &Value, st: &mut StreamState) -> (String, String) {
    let mut content_delta = String::new();
    let mut reasoning_delta = String::new();
    let ty = json.get("type").and_then(|t| t.as_str()).unwrap_or("");
    match ty {
        // message_start → usage.input_tokens
        "message_start" => {
            if let Some(i) = json
                .pointer("/message/usage/input_tokens")
                .and_then(|v| v.as_u64())
            {
                st.usage_in = i;
            }
            if let Some(c) = json
                .pointer("/message/usage/cache_read_input_tokens")
                .and_then(|v| v.as_u64())
            {
                st.cached = Some(c);
            }
        }
        // content_block_start → 按 index 开块（tool_use{id,name}）
        "content_block_start" => {
            let idx = json.get("index").and_then(|v| v.as_u64()).unwrap_or(0);
            if let Some(b) = json.get("content_block") {
                if b.get("type").and_then(|t| t.as_str()) == Some("tool_use") {
                    st.tool_blocks.insert(
                        idx,
                        (
                            b.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                            b.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                            String::new(),
                        ),
                    );
                }
            }
        }
        // content_block_delta → 按 index 分发三种 delta
        "content_block_delta" => {
            let idx = json.get("index").and_then(|v| v.as_u64()).unwrap_or(0);
            let d = json.get("delta");
            match d.and_then(|d| d.get("type")).and_then(|t| t.as_str()) {
                Some("text_delta") => {
                    if let Some(t) = d.and_then(|d| d.get("text")).and_then(|v| v.as_str()) {
                        st.content.push_str(t);
                        content_delta.push_str(t);
                    }
                }
                Some("thinking_delta") => {
                    if let Some(t) = d.and_then(|d| d.get("thinking")).and_then(|v| v.as_str()) {
                        st.reasoning.push_str(t);
                        reasoning_delta.push_str(t);
                    }
                }
                Some("input_json_delta") => {
                    if let Some(p) = d.and_then(|d| d.get("partial_json")).and_then(|v| v.as_str()) {
                        if let Some(entry) = st.tool_blocks.get_mut(&idx) {
                            entry.2.push_str(p);
                        }
                    }
                }
                _ => {}
            }
        }
        // content_block_stop → tool_use 块收尾（input_json_delta 累积的 JSON 到位）
        "content_block_stop" => {}
        // message_delta → usage.output_tokens（可能带 cache_read_input_tokens）
        "message_delta" => {
            if let Some(o) = json.pointer("/usage/output_tokens").and_then(|v| v.as_u64()) {
                st.usage_out = o;
            }
            if let Some(c) = json.pointer("/usage/cache_read_input_tokens").and_then(|v| v.as_u64()) {
                st.cached = Some(c);
            }
        }
        // message_stop / ping → 结束由流终止处理 / 忽略（ping 天然满足 chunk_timeout 语义）
        "error" => {
            // 转 Err（含"取消"以外文案，保证被台子重试一次）——由台子在 data 层识别。
        }
        _ => {}
    }
    (content_delta, reasoning_delta)
}

/// 判断 SSE 事件是否是 error 事件（台子据此转 Err 并走一次重试）。
pub(super) fn is_error_event(json: &Value) -> Option<String> {
    if json.get("type").and_then(|t| t.as_str()) == Some("error") {
        let msg = json
            .pointer("/error/message")
            .and_then(|v| v.as_str())
            .unwrap_or("Anthropic 流式 error 事件");
        return Some(format!("Anthropic 错误：{msg}"));
    }
    None
}

/// 流收尾：partial_json 拼装 tool_use → 标准 OpenAI tool_calls（§4.1b.2：id 天然有值）。
pub(super) fn finalize(st: StreamState) -> StreamOutcome {
    let tool_calls: Vec<Value> = st
        .tool_blocks
        .into_iter()
        .filter(|(_, (_, name, partial))| !name.is_empty() || !partial.is_empty())
        .map(|(idx, (id, name, partial))| {
            json!({
                "id": if id.is_empty() { format!("call_stream_{idx}") } else { id },
                "type": "function",
                "function": { "name": name, "arguments": if partial.is_empty() { "{}".to_string() } else { partial } }
            })
        })
        .collect();
    StreamOutcome {
        content: st.content,
        reasoning: st.reasoning,
        tool_calls,
        usage: (st.usage_in, st.usage_out),
        cached_tokens: st.cached,
    }
}

// ───────────────────────── 单测（§7.1 转换规则全表 + §7.2 手搓 mock）─────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg_with(base: &str, config: Value) -> AgentRuntimeConfig {
        let mut c = AgentRuntimeConfig::default();
        c.llm_base_url = base.into();
        c.llm_model_name = "claude-x".into();
        c.llm_api_key = "k".into();
        c.llm_config = config;
        c
    }

    /// §7.1 端点向量（与 openai::normalize_endpoint 共用同一批输入形状）。
    #[test]
    fn anthropic_endpoint_vectors() {
        assert_eq!(normalize_endpoint("https://api.anthropic.com"), "https://api.anthropic.com/v1/messages");
        assert_eq!(normalize_endpoint("https://api.anthropic.com/"), "https://api.anthropic.com/v1/messages");
        assert_eq!(normalize_endpoint("https://api.anthropic.com/v1"), "https://api.anthropic.com/v1/messages");
        assert_eq!(
            normalize_endpoint("https://api.anthropic.com/v1/messages"),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            normalize_endpoint("https://api.deepseek.com/anthropic"),
            "https://api.deepseek.com/anthropic/v1/messages"
        );
        assert_eq!(
            normalize_endpoint("https://api.deepseek.com/anthropic/v1"),
            "https://api.deepseek.com/anthropic/v1/messages"
        );
    }

    /// §7.1 ①：system 提取合并（多条按序 \n\n 合并、空则不发该字段）。
    #[test]
    fn system_extract_and_merge() {
        let cfg = cfg_with("https://api.anthropic.com", json!({}));
        let msgs = vec![
            json!({"role":"system","content":"A"}),
            json!({"role":"user","content":"hi"}),
            json!({"role":"system","content":"B"}),
        ];
        let body = build_request_body(&cfg, &msgs, &[], false);
        assert_eq!(body["system"], json!("A\n\nB"));
        // messages 里不应再有 system 角色
        let arr = body["messages"].as_array().unwrap();
        assert!(arr.iter().all(|m| m["role"] != json!("system")));

        let body2 = build_request_body(&cfg_with("https://a", json!({})), &[json!({"role":"user","content":"x"})], &[], false);
        assert!(body2.get("system").is_none(), "无 system 时不发该字段（空串会被官方拒绝）");
    }

    /// §7.1 ②③：tool_calls ↔ tool_use（arguments 非法 JSON 容错）+ 同轮多 tool 结果合并单条 user。
    #[test]
    fn tool_use_conversion_and_result_merging() {
        let cfg = cfg_with("https://a", json!({}));
        let msgs = vec![
            json!({"role":"user","content":"查天气"}),
            json!({"role":"assistant","content":"","tool_calls":[
                {"id":"t1","type":"function","function":{"name":"weather","arguments":"{\"city\":\"nj\"}"}},
                {"id":"t2","type":"function","function":{"name":"time","arguments":"不是JSON"}}
            ]}),
            json!({"role":"tool","tool_call_id":"t1","content":"晴"}),
            json!({"role":"tool","tool_call_id":"t2","content":"10点"}),
            json!({"role":"user","content":"总结"}),
        ];
        let body = build_request_body(&cfg, &msgs, &[], false);
        let arr = body["messages"].as_array().unwrap();
        // 形状：user → assistant(tool_use×2) → user(tool_result×2 合并) → user
        assert_eq!(arr.len(), 4, "两个 tool 结果必须合并进同一条 user");
        let asst = &arr[1];
        let blocks = asst["content"].as_array().unwrap();
        assert_eq!(blocks[0]["type"], json!("tool_use"));
        assert_eq!(blocks[0]["input"], json!({"city":"nj"}));
        // 非法 JSON：保留原文本 + warn（此处断言 input 落 _raw_arguments）
        assert_eq!(blocks[1]["input"]["_raw_arguments"], json!("不是JSON"));
        let merged = &arr[2];
        assert_eq!(merged["role"], json!("user"));
        let results = merged["content"].as_array().unwrap();
        assert_eq!(results.len(), 2, "同轮两个结果合并一条 user");
        assert_eq!(results[0]["type"], json!("tool_result"));
        assert_eq!(results[0]["tool_use_id"], json!("t1"));
    }

    /// §7.1 ⑤：参数映射——stop→stop_sequences、max_tokens 兜底 4096、penalty 丢弃。
    #[test]
    fn param_mapping_and_hard_requirements() {
        let cfg = cfg_with("https://a", json!({"stop":"A, B","frequencyPenalty":0.5,"presencePenalty":0.2,"topP":0.9}));
        let body = build_request_body(&cfg, &[json!({"role":"user","content":"x"})], &[], false);
        assert!(body.get("max_tokens").is_some(), "max_tokens 必填");
        assert_eq!(body["stop_sequences"], json!(["A","B"]));
        assert_eq!(body["top_p"], json!(0.9));
        assert!(body.get("frequency_penalty").is_none());
        assert!(body.get("presence_penalty").is_none());
    }

    /// §4.3D：带工具轮强制关闭 thinking；无工具轮 budget = min(max_tokens-1, 4096)。
    #[test]
    fn thinking_hard_constraints() {
        // 带工具：即使配置了 reasoning 也不发 thinking（签名回传未实现）
        let cfg = cfg_with("https://a", json!({"reasoning": true, "maxTokens": 8000}));
        let tools = vec![json!({"type":"function","function":{"name":"f","parameters":{"type":"object"}}})];
        let body = build_request_body(&cfg, &[json!({"role":"user","content":"x"})], &tools, false);
        assert!(body.get("thinking").is_none(), "带工具轮必须关闭 thinking");
        assert_eq!(body["tools"][0]["name"], json!("f"));
        assert!(body["tools"][0].get("input_schema").is_some());
        assert!(body["tools"][0].get("parameters").is_none(), "parameters 必须改名 input_schema");

        // 无工具：budget = min(8000-1, 4096) = 4096
        let body2 = build_request_body(&cfg, &[json!({"role":"user","content":"x"})], &[], false);
        assert_eq!(body2["thinking"]["budget_tokens"], json!(4096));

        // max_tokens 太小：budget = max_tokens-1 < 1024 → 整段关闭（1500 时 budget=1499 仍够下限）
        let small = cfg_with("https://a", json!({"reasoning": true, "maxTokens": 1024}));
        let body3 = build_request_body(&small, &[json!({"role":"user","content":"x"})], &[], false);
        assert_eq!(body3["max_tokens"], json!(1024));
        assert!(body3.get("thinking").is_none(), "budget 1023 不足 1024 必须整段关闭");
    }

    /// §7.1 ②：非流式响应 → 标准 OpenAI 形状（tool_calls.arguments = JSON.stringify(input)）。
    #[test]
    fn parse_response_to_openai_shape() {
        let data = json!({
            "content": [
                {"type":"thinking","thinking":"先想"},
                {"type":"text","text":"答案"},
                {"type":"tool_use","id":"tu1","name":"weather","input":{"city":"nj"}}
            ],
            "usage": {"input_tokens": 100, "output_tokens": 20}
        });
        let (msg, usage, cached) = parse_response(&data).unwrap();
        assert_eq!(msg["content"], json!("答案"));
        assert_eq!(msg["reasoning_content"], json!("先想"));
        let tc = msg["tool_calls"].as_array().unwrap();
        assert_eq!(tc.len(), 1);
        assert_eq!(tc[0]["id"], json!("tu1"));
        assert_eq!(tc[0]["function"]["name"], json!("weather"));
        assert_eq!(tc[0]["function"]["arguments"], json!(r#"{"city":"nj"}"#));
        assert_eq!(usage, (100, 20));
        assert_eq!(cached, None, "未开 cache_control 时 cache_read 缺失必须 None");
    }

    /// §7.2 手搓 SSE 状态机 fixture：text + thinking + tool_use 混合流
    /// （录自官方 Messages 流式形态：message_start → blocks → message_delta → message_stop）。
    #[test]
    fn sse_state_machine_full_flow() {
        let mut st = new_stream_state();
        let events = vec![
            json!({"type":"message_start","message":{"usage":{"input_tokens":120}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking"}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"推"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"text"}}),
            json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"你好"}}),
            json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"呀"}}),
            json!({"type":"content_block_stop","index":1}),
            json!({"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"tu9","name":"f"}}),
            json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"a\":"}}),
            json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"1}"}}),
            json!({"type":"content_block_stop","index":2}),
            json!({"type":"message_delta","usage":{"output_tokens":42}}),
            json!({"type":"message_stop"}),
        ];
        let mut content_out = String::new();
        let mut reasoning_out = String::new();
        for e in &events {
            let (cd, rd) = absorb_event(e, &mut st);
            content_out.push_str(&cd);
            reasoning_out.push_str(&rd);
        }
        assert_eq!(content_out, "你好呀");
        assert_eq!(reasoning_out, "推");
        let o = finalize(st);
        assert_eq!(o.content, "你好呀");
        assert_eq!(o.reasoning, "推");
        assert_eq!(o.usage, (120, 42));
        assert_eq!(o.cached_tokens, None);
        assert_eq!(o.tool_calls.len(), 1);
        assert_eq!(o.tool_calls[0]["id"], json!("tu9"));
        assert_eq!(o.tool_calls[0]["function"]["arguments"], json!("{\"a\":1}"));
    }

    /// ping 事件必须被忽略（chunk_timeout 语义天然满足），error 事件可被台子识别。
    #[test]
    fn ping_ignored_and_error_detectable() {
        let mut st = new_stream_state();
        let (cd, rd) = absorb_event(&json!({"type":"ping"}), &mut st);
        assert!((cd.is_empty() && rd.is_empty()));
        let err = is_error_event(&json!({"type":"error","error":{"message":"overloaded"}}));
        assert!(err.unwrap().contains("overloaded"));
        assert!(is_error_event(&json!({"type":"ping"})).is_none());
    }
}
