//! CLI 智能体子系统的入口（《CLI智能体接入方案》§3.2 · 批次 B17 / 阶段 S1，B18-A 补类型）。
//!
//! S1 只交付**协议层与进程层**两块能力：
//!  - `cli::process`：子进程 + 三条 stdio 管道 + 杀树 + 有界诊断缓冲（§4.2）；
//!  - `cli::acp`：ACP 报文层（分帧 / id 配对 / 到达序 / 反向请求 / **D1 闸门**，§4.3 + §4.3b）。
//!
//! 这里刻意**不做 `pub use` 再导出**：crate 根是 `mod agent;`（私有模块），
//! 再导出的名字在本 crate 内没有消费方，只会变成 `unused_imports`；
//! 引用请走全路径 `crate::agent::cli::acp::…` / `crate::agent::cli::process::…`。
//!
//! B18-A 落了数据层：`CliAgentConfig`（本文件）+ `agent_info.runtime_kind` / `cli_config`
//! 两列（v54）+ `AgentRuntimeConfig` 的两个新字段 + `config_loader` 的读列分支。
//! **`acp` / `process` 两个模块目前仍无生产调用点**——旁路接入（`runtime.rs`）、
//! 会话循环（`session_runner.rs`）、事件映射（`translator.rs`）是 B18-B（方案 §6 S2 余下部分）。
//! 收工口径请写"B18-A 数据层落地，旁路与落库未做"，**不许写"CLI 接入完成"**（§6 S2 状态上限）。

use serde::{Deserialize, Serialize};

/// 一个 CLI 智能体的运行时配置，对应 `agent_info.cli_config` 列里的 JSON 原文
/// （方案 §3.3）。字段名按前端 mapper 写入的 **camelCase** 收。为什么做成强类型而不是
/// 一路 `serde_json::Value`：这一列在库里是一整坨 TEXT，读侧键名拼错**不会报错**，
/// 只会静默落默认值（下面挂了 `default`）——"用户填了命令、会话却起不来"
/// 只有把形状钉在结构体与用例上才拦得住（同 B08 对 `api_protocol` 的口径）。
///
/// 解析发生在读侧（`config_loader`），**本结构不从 Rust 往回写**：写侧是向导与 MCP
/// 的 `agent_ui_*` 命令（B19/B20）。所以这里只保证「读得到的字段有类型」，
/// 不保证「未知键能被保留」——将来要加缓存 configOptions 之类的键，请连同 §3.3 一起改。
///
/// 形状上的三条硬约束（都来自实测，不是风格选择）：
///  1. `command` + `args` 分离：ACP 入口三种形态并存（子命令 / flag /
///     `node <bundle>.js --acp`），合并成一个字符串就得再做 shell 切分（§4.1）；
///  2. `command` 允许是宿主（`node` / `npx` / `bun`），第一个参数才是脚本路径；
///  3. `last_handshake.protocol_version` 落库是 JSON 数字——发请求时传字符串会被
///     agent 端报 `Invalid params`（§4.1 实测）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CliAgentConfig {
    /// 本地条目 id（复制成新条目时新生成，**不复用**旧 id——§4.1 条目模型）。
    pub entry_id: String,
    /// 用户自填的列表徽标名。v3 无内置厂商目录，徽标名只有这一个来源。
    pub display_name: String,
    /// 命令本体（用户填的原文，可能是宿主名、绝对路径或包装脚本）。
    pub command: String,
    /// 参数列表，逐条原样交给 `Command::args`，**禁 shell 展开**（§4.1 元字符直接拒绝）。
    pub args: Vec<String>,
    /// 环境变量。存 JSON 对象原文不拍平成 `Vec<(String, String)>`：向导要能标
    /// `sensitive`（§3.3），值形状因此不由本层决定。送给 `process::AgentProcess` 时
    /// 由 B18-B 现场转成它要的成对列表。
    pub env: serde_json::Map<String, serde_json::Value>,
    /// 会话工作目录。`None` = 对话时选 workspace（§3.3 原文是 JSON `null`，不是空串）。
    pub cwd: Option<String>,
    /// 解析链跑完后的绝对路径（§4.1 的 `resolvedCommand`）。`None` = 还没解析过。
    /// 真正的解析次序属 `registry.rs` = B19，本棒只把位置留出来。
    pub resolved_command: Option<String>,
    /// 该条目 `configOptions` 里用户选定的默认档位（§3.3）。空串 = 未选，
    /// 对应"agent 没广告就整体缺省"，不许兜一个猜测值。
    pub session_defaults: CliSessionDefaults,
    /// 用户自填的可选登录命令；空串则界面不出现「拉起登录」按钮（§4.4 第 3 条）。
    pub login_cmd: String,
    /// 用户自填的可选状态命令；空串则登录态退化为 `unknown` + 引导文案（§4.4 第 3 条）。
    pub status_cmd: String,
    /// 上一次 `initialize` 的应答缓存（§4.1 / §3.3）。`None` = 从未握手成功。
    /// 续接策略**只看这里的能力**，不看厂商名（§4.6）。
    pub last_handshake: Option<CliLastHandshake>,
}

/// `cli_config.sessionDefaults`：向导④选定、每次 `session/new` 想复用的两个档位。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CliSessionDefaults {
    pub model: String,
    pub mode: String,
}

/// `cli_config.lastHandshake`：握手结果缓存。
///
/// `agent_capabilities` 刻意留 **JSON 原文**：各家广告的 `sessionCapabilities`
/// 有数组也有对象（§3.3 的示例是数组），本层不预测归一形状；
/// 判定分支需要它时由 `session_runner`（B18-B）按 §4.6 的四档次序读。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CliLastHandshake {
    /// `initialize` 应答里的协议版本。`None` = 应答没带（区别于「v0」这种不存在的名）。
    pub protocol_version: Option<i64>,
    /// agent 自管的授权方法 id。非空时才是 §4.4 那条「唯一自动路径 = `authenticate`」。
    pub auth_methods: Vec<String>,
    pub agent_capabilities: serde_json::Value,
    /// 握手成功时刻（ISO 串，原样存 agent 侧/前端写入的值）。
    pub ok_at: Option<String>,
}

#[allow(dead_code)] // S1 只建能力、不接调用点（§6 S1 边界）。B18 接上 session_runner 后请删这两行豁免。
pub mod acp;
#[allow(dead_code)] // 同上，B18 接线后删。
pub mod process;

#[cfg(test)]
mod tests {
    use super::*;

    /// §3.3 的 JSON 形状必须能被本结构原样吃下——camelCase 写错一个字母，
    /// `#[serde(default)]` 会让它**静默落空值**（不是报错），CLI 智能体就成了
    /// "握手过但命令为空"。这条用例是那份形状的唯一机器凭证。
    #[test]
    fn cli_config_reads_the_documented_camel_case_shape() {
        let raw = r#"{
            "entryId": "cli-1796600000000",
            "displayName": "Qoder CLI CN",
            "command": "node",
            "args": ["C:\\x\\bundle\\qoderclicn.js", "--acp"],
            "env": {},
            "cwd": null,
            "resolvedCommand": "C:\\Program Files\\nodejs\\node.exe",
            "sessionDefaults": { "model": "qwen3.8-flash", "mode": "default" },
            "loginCmd": "",
            "statusCmd": "",
            "lastHandshake": {
                "protocolVersion": 1,
                "authMethods": ["qoderclicn-login"],
                "agentCapabilities": { "loadSession": true, "sessionCapabilities": ["resume", "list"] },
                "okAt": "2026-12-07T19:00:00+08:00"
            }
        }"#;
        let cfg: CliAgentConfig = serde_json::from_str(raw).expect("§3.3 的形状必须解析得动");
        assert_eq!(cfg.entry_id, "cli-1796600000000");
        assert_eq!(cfg.command, "node");
        assert_eq!(cfg.args.len(), 2, "args 逐条原样，不许被切分");
        assert_eq!(cfg.args[1], "--acp");
        assert_eq!(cfg.cwd, None, "cwd 的 null 是「对话时选」，不是空串");
        assert_eq!(cfg.session_defaults.model, "qwen3.8-flash");
        let hs = cfg.last_handshake.expect("握手缓存应就位");
        assert_eq!(hs.protocol_version, Some(1), "protocolVersion 是数字");
        assert_eq!(hs.auth_methods, vec!["qoderclicn-login".to_string()]);
        assert_eq!(hs.agent_capabilities["loadSession"], serde_json::json!(true), "能力存原文");
        assert!(hs.ok_at.unwrap().starts_with("2026-12-07"));
    }

    /// 半填的条目（新建向导只填了命令、还没握手）不许解析失败——
    /// 解析失败等于整份配置落 None，CLI 智能体直接起不来，比"少一个字段"严重得多。
    #[test]
    fn partial_entry_config_keeps_empty_not_broken() {
        let cfg: CliAgentConfig =
            serde_json::from_str(r#"{"command":"qoderclicn","args":["--acp"]}"#).unwrap();
        assert_eq!(cfg.command, "qoderclicn");
        assert_eq!(cfg.entry_id, "", "未入库的条目没有 id，但不算解析失败");
        assert!(cfg.last_handshake.is_none(), "没握手过 = None，区别于空缓存");
        assert_eq!(cfg.session_defaults, CliSessionDefaults::default());
        assert!(cfg.env.is_empty());
    }

    /// 键名漂移要当场红：`loginCmd` 写成 `login_cmd` 时不得被认成"用户没填"。
    #[test]
    fn snake_case_keys_are_not_silently_accepted() {
        let cfg: CliAgentConfig =
            serde_json::from_str(r#"{"command":"x","login_cmd":"y login"}"#).unwrap();
        assert_eq!(cfg.login_cmd, "", "snake_case 键不吃——写侧必须按 §3.3 的 camelCase");
    }
}
