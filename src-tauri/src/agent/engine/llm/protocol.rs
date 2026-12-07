//! 协议无关类型与统一错误约定（B07 阶段一从 `engine/llm.rs` 迁入）。
//!
//! 台子（`mod.rs`）与各家 backend 共同引用的类型层；B08 阶段二在此追加
//! `LlmProtocol` 枚举与 backend 三函数类型别名，本阶段不预置。

use serde_json::Value;

/// 模型接口协议（B08 阶段二）。**用枚举而非 String**：让"未知协议"在类型上不可表示
/// （方案 §3.2）——回退发生在读侧（`parse`），不在用侧。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum LlmProtocol {
    /// OpenAI 兼容（`/chat/completions`，现状唯一路径）。
    #[default]
    OpenAi,
    /// Anthropic Messages（`{base}/v1/messages`，含 DeepSeek `/anthropic` 兼容层）。
    Anthropic,
}

impl LlmProtocol {
    /// 台账/表列值 → 协议。空串 = 老库缺列/旧模型行，落默认档**不告警**（升级顺序容错，
    /// 与 config_loader 对 run_mode 的处理同款）；非空未知值也落默认档，但由调用方
    /// `warn` 点名原值——"静默吞掉用户配置"比"落回已知安全档"更危险的是前者无声。
    pub(crate) fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "" => Self::default(),
            "openai" => Self::OpenAi,
            "anthropic" => Self::Anthropic,
            _ => Self::default(),
        }
    }

    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Anthropic => "anthropic",
        }
    }
}

/// 流式调用的聚合结果（一轮 ReAct 的 LLM 输出）。
pub(crate) struct StreamOutcome {
    /// 模型输出正文（终态轮为回答；工具轮多为规划/分析短文，可空）。
    pub(crate) content: String,
    /// 模型推理字段（DeepSeek 风格 `reasoning` / `reasoning_content`）。
    pub(crate) reasoning: String,
    /// 标准 OpenAI 格式的 tool_calls（流式增量已按 index 归并完整）。
    pub(crate) tool_calls: Vec<Value>,
    /// 本轮 LLM 真实 token 用量（prompt / completion），取自 OpenAI 响应的 `usage`。
    /// 跨所有 ReAct 轮累计即为整轮任务的真实消耗，替代前端基于「仅首尾文本」的估算
    /// （旧估算会把 system prompt / 工具定义 / 中间工具往返全部漏掉，导致 token 严重低估）。
    pub(crate) usage: (u64, u64),
    /// 网关报的**命中缓存的 prompt token 数**（OpenAI 兼容协议里的
    /// `usage.prompt_tokens_details.cached_tokens`）。
    ///
    /// `None` 与 `Some(0)` 是两件事，必须分开：`None` = 这个网关根本不透传该字段，
    /// `Some(0)` = 透传了但这次没命中。T4-a 的全部判断都压在这一个区分上——
    /// 聚合网关（api.apiget.store）到底有没有在做自动前缀缓存，
    /// 只有把这两个值区分开才量得出来。用 0 冒充 None 会把"网关不报"
    /// 误判成"缓存无效"，反过来也一样。
    pub(crate) cached_tokens: Option<u64>,
}

/// 用户取消哨兵错误（P0-4 洞一）：与流式侧 `call_llm_stream_once` 同串（含「取消」），
/// 上层重试逻辑 `e.contains("取消")` 可识别为不可重试、直接透传。
pub(crate) fn user_cancelled_err() -> String {
    "任务已被用户取消".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 协议解析三态：空/未知落默认（OpenAi）、大小写与空白容错、显式 anthropic 生效。
    #[test]
    fn llm_protocol_parse_fallback() {
        assert_eq!(LlmProtocol::parse(""), LlmProtocol::OpenAi);
        assert_eq!(LlmProtocol::parse("  "), LlmProtocol::OpenAi);
        assert_eq!(LlmProtocol::parse("OpenAI"), LlmProtocol::OpenAi);
        assert_eq!(LlmProtocol::parse("anthropic"), LlmProtocol::Anthropic);
        assert_eq!(LlmProtocol::parse("Anthropic "), LlmProtocol::Anthropic);
        assert_eq!(LlmProtocol::parse("deepseek-native"), LlmProtocol::OpenAi, "未知值落默认档");
        assert_eq!(LlmProtocol::default(), LlmProtocol::OpenAi);
    }

    /// 形状契约（§4.1b）：取消哨兵串必须含「取消」——重试包装层以它判"不可重试"，
    /// 调用方以它识别用户取消。这是跨层字符串契约，改名即断链。
    #[test]
    fn cancelled_sentinel_contains_cancel_marker() {
        assert!(user_cancelled_err().contains("取消"));
    }

    /// StreamOutcome 的键集合在协议翻译后必须稳定（tool_round 按
    /// `content` / `reasoning` / `tool_calls` / `usage` / `cached_tokens` 消费）。
    #[test]
    fn stream_outcome_field_contract() {
        let o = StreamOutcome {
            content: "a".into(),
            reasoning: "r".into(),
            tool_calls: vec![],
            usage: (1, 2),
            cached_tokens: None,
        };
        assert_eq!(o.usage, (1, 2));
        assert!(o.cached_tokens.is_none());
    }
}
