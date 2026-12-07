//! OpenAI 兼容协议的翻译层（B07 阶段一从 `engine/llm.rs` 原样搬迁）。
//!
//! 职责边界（方案 §4.1/§4.2）：端点规整、请求体构造（含参数投递与 reasoning 归一）、
//! SSE chunk 吸收、usage 解析、响应 message 规范化、缓存键。HTTP 发送、双超时、
//! 取消并发、心跳、重试、限流**不在此处**——它们是台子（`mod.rs`）的通用件，
//! 在本文件里重新实现即为设计违例（红线 4）。

use serde_json::{json, Value};

use crate::agent::types::AgentRuntimeConfig;
use crate::agent::engine::runtime::{clip, describe_value_shape, extract_message_text};

/// 把 base_url 规整为 `/chat/completions` 端点（兼容用户填 `/v1` 或完整地址）。
/// 与 Anthropic 版（B08 的 `normalize_endpoint`）共用测试向量表（§7.1）。
pub(super) fn normalize_endpoint(base: &str) -> String {
    let trimmed = base.trim_end_matches('/');
    if trimmed.ends_with("/chat/completions") {
        trimmed.to_string()
    } else if trimmed.ends_with("/v1") {
        format!("{trimmed}/chat/completions")
    } else if trimmed.ends_with("/v1/") {
        format!("{trimmed}chat/completions")
    } else {
        format!("{trimmed}/chat/completions")
    }
}

/// 把角色/模型的参数副本落到 OpenAI 线协议上（M2-5）。
///
/// 为什么不照旧 `body[k] = v` 原样塞：`models.config` 与 `agent_info.llm_config` 存的是
/// **前端表单的 camelCase 键**（见 `src/components/model/paramFields.ts`），网关认的是 snake_case。
/// 原写法的结果是：`temperature` 碰巧同名所以生效，`maxTokens` / `topP` 变成两个没人认的字段——
/// 向导里「最大输出」「Top P」设了等于没设（方案 §2 #10 的另一半，本轮一并治）。
///
/// 同时按**白名单**投递，不是黑名单：不在表里的键（`contextLength` 前端算窗口压力用、
/// `visionDetail` / `supportedInputs` / `maxImages` 多模态装配用、`systemPrompt` 属提示装配）
/// 一律不进请求体。严格网关会对未知字段直接 400，而且"参数表里多一个键就多发一个键"
/// 本身就是把 UI 字段名当协议字段名用——那正是这次要修的错。
/// `model` / `messages` / `stream` 由调用方决定，任何配置都不得覆盖（沿用旧实现的三条屏蔽）。
fn apply_llm_params(body: &mut serde_json::Value, params: &serde_json::Value) {
    // 前端 camelCase → OpenAI 线协议名。同名键省略（temperature 已同名）。
    const RENAME: &[(&str, &str)] = &[
        ("topP", "top_p"),
        ("maxTokens", "max_tokens"),
        ("frequencyPenalty", "frequency_penalty"),
        ("presencePenalty", "presence_penalty"),
    ];
    // 线协议同名直发的键。`reasoning` 的布尔→字典归一化由调用方紧随其后处理。
    const PASSTHROUGH: &[&str] = &["temperature", "reasoning", "stop"];
    const RESERVED: &[&str] = &["model", "messages", "stream"];

    let Some(src) = params.as_object() else { return };
    let Some(obj) = body.as_object_mut() else { return };
    for (k, v) in src {
        if RESERVED.contains(&k.as_str()) {
            continue;
        }
        if let Some((_, wire)) = RENAME.iter().find(|(from, _)| from == k) {
            obj.insert((*wire).to_string(), wire_value(v, *wire));
            continue;
        }
        if PASSTHROUGH.contains(&k.as_str()) {
            obj.insert(k.clone(), wire_value(v, k));
        }
    }
}

/// 个别键的取值形态需要在线协议侧归一：`stop` 在表单里是「多个用逗号分隔」的单行文本，
/// 线协议要的是字符串数组。其余键原样透传。
fn wire_value(v: &serde_json::Value, wire: &str) -> serde_json::Value {
    if wire == "stop" {
        if let Some(s) = v.as_str() {
            let parts: Vec<&str> = s.split(',').map(str::trim).filter(|x| !x.is_empty()).collect();
            if !parts.is_empty() {
                return serde_json::json!(parts);
            }
        }
    }
    v.clone()
}

/// reasoning 布尔→字典归一：部分网关（如 gmi-serving）的 OpenAI Chat 模型要求
/// `reasoning` 为字典而非布尔。true→{}（开启默认推理）；false→移除该字段。
/// 流式与非流式两处构造体后各调一次（原 llm.rs:237-251 / :661-675 同款）。
fn normalize_reasoning_flag(body: &mut Value, via: &str) {
    if let Some(obj) = body.as_object_mut() {
        let action = match obj.get("reasoning") {
            Some(v) if v.is_boolean() => Some(v.as_bool() == Some(true)),
            _ => None,
        };
        if let Some(enabled) = action {
            if enabled {
                obj.insert("reasoning".into(), json!({}));
                tracing::info!("[agent] {via}: reasoning=true 归一化为 {{}}（网关要求字典）");
            } else {
                obj.remove("reasoning");
                tracing::info!("[agent] {via}: reasoning=false 已移除");
            }
        }
    }
}

/// OpenAI 请求体构造（非流式 `stream:false` / 流式 `stream:true` 两态合一）。
/// 原两处构造（llm.rs:221-232 / :644-658）逻辑一致处合并，差异仅
/// `stream` 布尔与流式独有的 `stream_options.include_usage`。
pub(super) fn build_request_body(
    cfg: &AgentRuntimeConfig,
    messages: &[Value],
    tools: &[Value],
    stream: bool,
) -> Value {
    let mut body = json!({
        "model": cfg.llm_model_name,
        "messages": messages,
        "stream": stream,
    });
    if stream {
        // 显式要求网关在流的最后一个 chunk 返回 usage（OpenAI 风格），
        // 否则部分网关默认不下发，导致前端拿不到真实 token 用量。
        body["stream_options"] = json!({ "include_usage": true });
    }
    // 注入智能体私有参数副本（M2-5：按线协议名投递）
    apply_llm_params(&mut body, &cfg.llm_config);
    if !tools.is_empty() {
        body["tools"] = json!(tools);
        body["tool_choice"] = json!("auto");
    }
    normalize_reasoning_flag(&mut body, if stream { "call_llm_stream" } else { "call_llm" });
    body
}

/// 解析一段 `usage` 对象：`(prompt, completion)` 与缓存命中数。
///
/// 两个返回值都用 `Option`，且**语义不同**不能合并：
/// 前者缺字段 = 这个网关压根没回 usage（老问题，已有兜底）；
/// 后者缺字段 = 网关不透传 `prompt_tokens_details`，这正是 T4-a 要测的东西本身。
/// 所以这里绝不能用 `unwrap_or(0)` 把"没报"说成"命中 0 token"。
pub(super) fn read_usage(u: &serde_json::Map<String, Value>) -> (Option<(u64, u64)>, Option<u64>) {
    let pair = match (
        u.get("prompt_tokens").and_then(|v| v.as_u64()),
        u.get("completion_tokens").and_then(|v| v.as_u64()),
    ) {
        (Some(p), Some(c)) => Some((p, c)),
        _ => None,
    };
    let cached = u
        .get("prompt_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(|v| v.as_u64());
    (pair, cached)
}

/// 吸收一个 SSE `chat.completion.chunk`：聚合 `delta.content`、`delta.reasoning`（含
/// `reasoning_content` 别名）与 `delta.tool_calls` 增量（按 index 归并 id/name/arguments）。
pub(super) fn absorb_stream_delta(
    json: &Value,
    content: &mut String,
    reasoning: &mut String,
    tc_acc: &mut std::collections::BTreeMap<u64, (String, String, String)>,
) -> (String, String) {
    let mut content_delta = String::new();
    let mut reasoning_delta = String::new();
    let delta = json
        .get("choices")
        .and_then(|c| c.as_array())
        .and_then(|c| c.first())
        .and_then(|c| c.get("delta"));
    let Some(delta) = delta else {
        return (content_delta, reasoning_delta);
    };

    if let Some(c) = delta.get("content").and_then(|v| v.as_str()) {
        content.push_str(c);
        content_delta.push_str(c);
    }
    // DeepSeek 等风格的推理字段（两种命名兼容）
    for key in ["reasoning", "reasoning_content"] {
        if let Some(r) = delta.get(key).and_then(|v| v.as_str()) {
            reasoning.push_str(r);
            reasoning_delta.push_str(r);
        }
    }
    if let Some(tcs) = delta.get("tool_calls").and_then(|v| v.as_array()) {
        for tc in tcs {
            let idx = tc.get("index").and_then(|v| v.as_u64()).unwrap_or(0);
            let entry = tc_acc.entry(idx).or_default();
            if let Some(id) = tc.get("id").and_then(|v| v.as_str()) {
                entry.0 = id.to_string();
            }
            if let Some(f) = tc.get("function") {
                if let Some(n) = f.get("name").and_then(|v| v.as_str()) {
                    entry.1.push_str(n);
                }
                if let Some(a) = f.get("arguments").and_then(|v| v.as_str()) {
                    entry.2.push_str(a);
                }
            }
        }
    }
    (content_delta, reasoning_delta)
}

/// 归并后的增量 tool_calls → 标准 OpenAI 格式（与 parse_tool_call 期望一致）。
pub(super) fn finalize_tool_calls(
    tc_acc: std::collections::BTreeMap<u64, (String, String, String)>,
) -> Vec<Value> {
    tc_acc
        .into_iter()
        .map(|(idx, (id, name, args))| {
            json!({
                "id": if id.is_empty() { format!("call_stream_{idx}") } else { id },
                "type": "function",
                "function": { "name": name, "arguments": args }
            })
        })
        .collect()
}

/// 给请求打上缓存键（T4-b/T4-c）。**仅 OpenAI 分支调用**——协议无关的体量日志
/// 见 `mod.rs::log_request_shape`（§4.5 拆分：仪器不随协议分支消失）。
///
/// ## 缓存键的依据
///
/// T4-c 真实规模实测：命中率 51.4%，而**未命中的形态是"整段 0"而不是"命中一半"**；
/// 同时逐字相同的规划调用跨运行能命中 95%。⇒ 失败更像"请求被分到不同上游 worker"，
/// 不是我们的 prompt 有抖动。OpenAI 兼容协议里的 `prompt_cache_key` 正是给网关做亲和
/// 分流的钩子；聚合网关不支持就是多一个被忽略的字段，代价是一个字段。
///
/// ## 键的粒度选 agent_id，而且刻意不含 session / workspace
///
/// 同一角色的 system 段与 tools 数组从 T4-a 起跨运行逐字相同，按角色聚组才能让复用发生在
/// **运行之间**；带上 session 就把同一角色的多次运行拆成不同键，正好丢掉想要的那部分复用。
pub(super) fn set_prompt_cache_key(body: &mut Value, cfg: &AgentRuntimeConfig) {
    body["prompt_cache_key"] = json!(format!("workduo:{}", cfg.agent_id));
}

/// 非流式响应解析：取 `choices[0].message` 并做规范化（原 llm.rs:357-411 原样搬迁）。
///
/// reasoning 模型返空兼容（gemma4 等）：非流式响应可能把实际内容放非标准位置——
/// content 为多模态数组（[{type:"text",text:...}]）、或全落 `reasoning`/`reasoning_content`
/// 字段（字符串或对象）。统一回退：规范化提取文本，content 空时逐级回填（打 WARN 便于观察）。
pub(super) fn parse_response_message(data: &Value) -> Result<Value, String> {
    let mut message = data
        .get("choices")
        .and_then(|c| c.as_array())
        .and_then(|c| c.first())
        .and_then(|c| c.get("message"))
        .cloned()
        .ok_or_else(|| "LLM 响应缺少 choices[0].message".to_string())?;

    {
        let content_text = extract_message_text(message.get("content"));
        if content_text.trim().is_empty() {
            // 诊断：打印 message 字段名与 reasoning 字段形态，一次性揭示网关真实结构。
            let keys: Vec<String> = message
                .as_object()
                .map(|o| o.keys().cloned().collect())
                .unwrap_or_default();
            let reason_ty = message.get("reasoning").map(describe_value_shape);
            let reason_c_ty = message.get("reasoning_content").map(describe_value_shape);
            tracing::warn!(
                "[agent] call_llm: content 规范化提取为空，message 字段={:?} reasoning形态={:?} reasoning_content形态={:?} message原始（截断）={}",
                keys,
                reason_ty,
                reason_c_ty,
                clip(&message.to_string(), 800)
            );
            let alt = extract_message_text(message.get("reasoning_content"))
                .trim()
                .to_string();
            let alt = if alt.is_empty() {
                extract_message_text(message.get("reasoning")).trim().to_string()
            } else {
                alt
            };
            if !alt.is_empty() {
                tracing::warn!(
                    "[agent] call_llm: 回退用 reasoning 文本作为响应内容（{}字符，reasoning 模型返空兼容）",
                    alt.chars().count()
                );
                if let Some(obj) = message.as_object_mut() {
                    obj.insert("content".into(), json!(alt));
                }
            }
        } else {
            // content 为数组等非字符串形态：规范化为字符串，避免下游 as_str() 解析为空。
            let raw = message.get("content").map(|v| v.to_string()).unwrap_or_default();
            if raw != format!("\"{}\"", content_text) {
                if let Some(obj) = message.as_object_mut() {
                    obj.insert("content".into(), json!(content_text));
                }
            }
        }
    }

    Ok(message)
}

// ───────────────────────── 单测（随迁自原 llm.rs tests，§4.2 验收口径）─────────────────────────

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// §7.1 单一事实源的读取口（B14 步 6 起真接线，此前两侧各抄一份字面量）。
    ///
    /// 路径写法照方案给的：`CARGO_MANIFEST_DIR` = `src-tauri/`，回一级进 `src/assets/test/`。
    /// `pub(super)` 是为了让同级的 `anthropic.rs` 测试模块也走这**同一个**读点，
    /// 不复制一份 `fs::read_to_string`——复制的那份会先烂。
    /// 函数本身要 `pub`（不是 `pub(super)`）：`pub(super)` 只到 `openai`，同级模块够不着。
    pub fn endpoint_vectors(protocol: &str) -> Vec<(String, String)> {
        const FILE: &str = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../src/assets/test/endpoint-vectors.json"
        );
        let raw = std::fs::read_to_string(FILE)
            .unwrap_or_else(|e| panic!("读不到 §7.1 端点向量表 {FILE}：{e}"));
        let parsed: serde_json::Value =
            serde_json::from_str(&raw).expect("endpoint-vectors.json 不是合法 JSON");
        let arr = parsed
            .get(protocol)
            .and_then(|v| v.as_array())
            .unwrap_or_else(|| panic!("endpoint-vectors.json 缺 {protocol} 数组"));
        arr.iter()
            .map(|e| {
                let input = e["in"].as_str().expect("向量条目缺 in").to_string();
                let out = e["out"].as_str().expect("向量条目缺 out").to_string();
                (input, out)
            })
            .collect()
    }

    /// M2-5：参数副本必须按线协议名投递。入参取自真库里角色 llm_config 的实际形状
    /// （camelCase 九个键）。修前这条挂在 max_tokens 上——旧实现发出去的是 maxTokens，网关不认。
    #[test]
    fn llm_params_reach_the_wire_with_protocol_names() {
        let params = serde_json::json!({
            "temperature": 0.3,
            "topP": 1,
            "maxTokens": 1,
            "contextLength": 1000000,
            "visionDetail": "auto",
            "supportedInputs": ["image"],
            "maxImages": 5,
            "reasoning": true,
            "stream": true
        });
        let mut body = serde_json::json!({ "model": "m", "messages": [], "stream": false });
        apply_llm_params(&mut body, &params);

        assert_eq!(body["max_tokens"], serde_json::json!(1), "最大输出必须真的进请求体");
        assert_eq!(body["top_p"], serde_json::json!(1));
        assert_eq!(body["temperature"], serde_json::json!(0.3));
        assert!(body.get("reasoning").is_some(), "reasoning 留给调用方做布尔到字典的归一");
        for junk in ["maxTokens", "topP", "contextLength", "visionDetail", "supportedInputs", "maxImages"] {
            assert!(body.get(junk).is_none(), "{} 不该出现在请求体里", junk);
        }
        // 角色副本里的 stream=true 不得把非流式调用改成流式（沿用旧实现的三条屏蔽）
        assert_eq!(body["stream"], serde_json::json!(false));
    }

    #[test]
    fn llm_params_normalize_stop_to_array() {
        let params = serde_json::json!({ "stop": "END, STOP" });
        let mut body = serde_json::json!({});
        apply_llm_params(&mut body, &params);
        assert_eq!(body["stop"], serde_json::json!(["END", "STOP"]));
    }

    /// §7.1 端点规整向量表（OpenAI 侧）——断言对象是 `src/assets/test/endpoint-vectors.json`
    /// 这个文件本身。另两个读点：本文件往下的 anthropic 侧同名测试（在 `anthropic.rs`）
    /// 与 vitest 的 `src/utils/modelTest.test.ts`（TS 侧 `resolveEndpoint`）。
    /// 改表 → 三处一起红，这才叫防漂移；抄两份字面量 + 一句注释只防得住眼睛。
    #[test]
    fn normalize_endpoint_vectors() {
        let vectors = endpoint_vectors("openai");
        assert!(
            vectors.len() >= 10,
            "向量表 openai 侧应 ≥10 条（§7.1），实读 {} 条",
            vectors.len()
        );
        for (input, expected) in &vectors {
            assert_eq!(&normalize_endpoint(input), expected, "openai 端点规整不符：{input}");
        }
    }

    /// T4-b：缓存键必须是 agent 粒度，且**不能**含 session/workspace。
    /// 带上 session 就把同一角色的多次运行拆成不同键，正好丢掉跨运行复用——
    /// 而跨运行复用是 T4-c 唯一实测到的高命中场景（规划调用 95%）。
    #[test]
    fn cache_key_is_agent_scoped_and_carries_no_session() {
        let mut cfg = AgentRuntimeConfig::default();
        cfg.agent_id = "agt-42".into();
        cfg.workspace = Some("E:/ws".into());
        cfg.session_id = Some("sess-7".into());
        let mut body = json!({"model": "m"});
        set_prompt_cache_key(&mut body, &cfg);
        assert_eq!(body["prompt_cache_key"], json!("workduo:agt-42"));
        let key = body["prompt_cache_key"].as_str().unwrap().to_string();
        assert!(!key.contains("sess-7"), "键里混进 session 就没法跨运行复用：{key}");
        assert!(!key.contains("E:/ws"), "键里混进 workspace 同理：{key}");
    }

    /// reasoning 布尔归一：true→{}、false→移除、非布尔原样。
    #[test]
    fn reasoning_flag_normalization() {
        let mut b = json!({"reasoning": true});
        normalize_reasoning_flag(&mut b, "测试");
        assert_eq!(b["reasoning"], json!({}));
        let mut b = json!({"reasoning": false});
        normalize_reasoning_flag(&mut b, "测试");
        assert!(b.get("reasoning").is_none());
        let mut b = json!({"reasoning": {"effort": "high"}});
        normalize_reasoning_flag(&mut b, "测试");
        assert_eq!(b["reasoning"], json!({"effort": "high"}));
    }

    /// SSE 吸收：正文/推理增量返回值、tool_calls 按 index 归并、[DONE] 外的 usage 不在本层。
    #[test]
    fn absorb_stream_delta_merges_by_index() {
        let mut content = String::new();
        let mut reasoning = String::new();
        let mut tc = Default::default();
        let (cd, rd) = absorb_stream_delta(
            &json!({"choices":[{"delta":{"content":"你","reasoning":"想"}}]}),
            &mut content, &mut reasoning, &mut tc,
        );
        assert_eq!((cd.as_str(), rd.as_str()), ("你", "想"));
        absorb_stream_delta(
            &json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"f","arguments":"{\"a\""}}]}}]}),
            &mut content, &mut reasoning, &mut tc,
        );
        absorb_stream_delta(
            &json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":":1}"}}]}}]}),
            &mut content, &mut reasoning, &mut tc,
        );
        let calls = finalize_tool_calls(tc);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["id"], json!("c1"));
        assert_eq!(calls[0]["function"]["arguments"], json!("{\"a\":1}"));
    }

    /// usage 双 Option 语义：缺 prompt_tokens_details.cached_tokens 必须 None，
    /// 不得塌成 0（"网关不报"≠"命中 0"，T4-a 的判断压在这个区分上）。
    #[test]
    fn read_usage_keeps_none_vs_zero_distinction() {
        let mut u = serde_json::Map::new();
        u.insert("prompt_tokens".into(), json!(10));
        u.insert("completion_tokens".into(), json!(5));
        let (pair, cached) = read_usage(&u);
        assert_eq!(pair, Some((10, 5)));
        assert!(cached.is_none(), "缺 cached_tokens 字段必须是 None");
        let mut u2 = u.clone();
        u2.insert("prompt_tokens_details".into(), json!({"cached_tokens": 0}));
        let (_, cached2) = read_usage(&u2);
        assert_eq!(cached2, Some(0), "显式 0 与缺失必须可区分");
    }

    /// 非流式解析：reasoning 模型返空回填（content 空时取 reasoning_content）。
    #[test]
    fn parse_response_falls_back_to_reasoning_text() {
        let data = json!({"choices":[{"message":{"content":"","reasoning_content":"真实回答"}}]});
        let m = parse_response_message(&data).unwrap();
        assert_eq!(m["content"], json!("真实回答"));
    }
}
