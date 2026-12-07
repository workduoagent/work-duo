//! ACP 报文层（《CLI智能体接入方案》§4.3 / §4.3b · 批次 B17 / 阶段 S1）。
//!
//! newline-delimited JSON-RPC 2.0 over stdio。报文词汇与错误语义参照
//! `src-tauri/src/mcp.rs`（同一套 request / notification / error 三分法），载体从 HTTP 换成管道。
//!
//! 本文件同时是 **D1 闸门的唯一落点**（方案 §2 红线 7 + §10-D1 定案）：
//! "只开读 + 每次必问 + 不记住"这四条在 S1 就是可断言的代码，不是等 S2 补的注释——
//! §6 S1 第 2 条的理由是"越早在协议层锁住，越不容易在 S2/S5 被'功能跑通'冲掉"。
//! 四项闸门各有端到端用例（`d1_gate_*`，真起 node 跑 `fake_acp_agent.mjs`），
//! 且每条都带正/负对照（方案抬头护栏一：越权要两档对照，只验"拒"不算验过闸门）。
//!
//! **S1 不做的事**：不发 `agent-event`、不落库、不接 `runtime.rs` 旁路。事件映射（§4.5）
//! 与落库是 B18 的活；本模块只对外提供"收得到的入站队列"和"答得回去的反向请求处理"。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, oneshot, Mutex as TokioMutex};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

use crate::agent::cli::process::{
    spawn_terminal, AgentProcess, ByteRing, ProcessHandle, SpawnSpec, TerminalHandle,
    TerminalProcess, TERMINAL_OUTPUT_CAPACITY,
};

/* ============================ 版本 / 方法名 / 常量 ============================ */

/// ACP 协议版本 v1。
pub const PROTOCOL_VERSION_V1: u64 = 1;
/// ACP 协议版本 v2。
pub const PROTOCOL_VERSION_V2: u64 = 2;

/// 我方在 `initialize` 里主张的版本（agent 不支持会回它自己的最高版，见 §4.3b）。
pub const OFFERED_PROTOCOL_VERSION: u64 = PROTOCOL_VERSION_V2;

/// 握手 / 会话控制类请求的硬超时（§4.3 末条"握手 30s 硬超时"）。
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

/// 单帧上限。超过即按协议违例丢弃而不是无限缓冲——`BufReader::lines()` 自身不设上限，
/// 一个不写换行的畸形 agent 能把内存吃穿，兜底只能做在我们这一侧。
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// `terminal/outputByteLimit` 的缺省值（T3 `clientTerminals.ts:22` `DEFAULT_OUTPUT_BYTE_LIMIT`）。
pub const TERMINAL_DEFAULT_OUTPUT_BYTES: usize = 4 * 1024 * 1024;

/// 并发 / 未释放终端上限（T3 `clientTerminals.ts:18-20`：live 16 / unreleased 64 / retained 32）。
pub const MAX_LIVE_TERMINALS: usize = 16;
/// 见 `MAX_LIVE_TERMINALS`。
pub const MAX_UNRELEASED_TERMINALS: usize = 64;

/// 方法名常量。逐条核过 `E:\Codes\ABC\t3code\packages\effect-acp\src\rpc.ts:11-30` 与
/// `_generated/meta.gen.ts`（**只读核对，未 import、未搬代码**）。
///
/// 方案 §4.3 点名三条"拼错就打到不存在的方法上"的坑，都在这里定死：
/// - `session/set_config_option`（**不是** `set_session_mode`；v1/v2 都有）；
/// - `terminal/wait_for_exit`（**不是** `terminal/wait_for_terminal_exit`）；
/// - v1 专有 `session/load` / `session/set_mode` / `session/set_model`；v2 无（改 `replayFrom`）。
pub mod method {
    // —— client → agent ——
    pub const INITIALIZE: &str = "initialize";
    pub const AUTHENTICATE: &str = "authenticate";
    pub const AUTH_LOGIN: &str = "auth/login";
    pub const SESSION_NEW: &str = "session/new";
    pub const SESSION_PROMPT: &str = "session/prompt";
    pub const SESSION_CANCEL: &str = "session/cancel";
    pub const SESSION_SET_CONFIG_OPTION: &str = "session/set_config_option";
    pub const SESSION_LOAD: &str = "session/load";
    pub const SESSION_SET_MODE: &str = "session/set_mode";
    pub const SESSION_SET_MODEL: &str = "session/set_model";
    pub const SESSION_CLOSE: &str = "session/close";
    pub const SESSION_DELETE: &str = "session/delete";
    pub const SESSION_LIST: &str = "session/list";
    pub const SESSION_FORK: &str = "session/fork";
    pub const SESSION_RESUME: &str = "session/resume";
    // —— agent → client（反向）——
    pub const SESSION_UPDATE: &str = "session/update";
    pub const SESSION_REQUEST_PERMISSION: &str = "session/request_permission";
    pub const FS_READ_TEXT_FILE: &str = "fs/read_text_file";
    pub const FS_WRITE_TEXT_FILE: &str = "fs/write_text_file";
    pub const TERMINAL_CREATE: &str = "terminal/create";
    pub const TERMINAL_OUTPUT: &str = "terminal/output";
    pub const TERMINAL_WAIT_FOR_EXIT: &str = "terminal/wait_for_exit";
    pub const TERMINAL_KILL: &str = "terminal/kill";
    pub const TERMINAL_RELEASE: &str = "terminal/release";
}

/// JSON-RPC 标准错误码。`-32601` 是 §4.3 里 fs 写"回 method not found 语义"的出处。
pub mod error_code {
    // 其余标准码（-32700 / -32600）本轮不发：入站错误我们只原样带 code，
    // 出站畸形走 decode 通道而不是回错。谁要用谁再加，别先占位。
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const INTERNAL_ERROR: i64 = -32603;
}

/// `stopReason` 的 v1 封闭集（逐字核 `schema-v1.gen.ts:1188` 五态）。
///
/// v2 是开放串（`schema.gen.ts:517-522`），所以"表外值不当合法态"这条判据**只对 v1 成立**。
pub const V1_STOP_REASONS: [&str; 5] = [
    "end_turn",
    "max_tokens",
    "max_turn_requests",
    "refusal",
    "cancelled",
];

/* ============================ id / 帧 / 错误 ============================ */

/// JSON-RPC id：协议允许数字或字符串，**回包必须原样回类型**（`RequestId = number | string`）。
/// 我方出站一律用数字；入站两种都吃——§7.2 点名"string id 与 number id 混用"是
/// T3 `protocol.test.ts` 明确测过的边界。
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum RpcId {
    Num(i64),
    Str(String),
}

impl RpcId {
    pub fn from_value(v: &Value) -> Option<RpcId> {
        match v {
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    Some(RpcId::Num(i))
                } else {
                    n.as_u64().and_then(|u| i64::try_from(u).ok()).map(RpcId::Num)
                }
            }
            Value::String(s) => Some(RpcId::Str(s.clone())),
            _ => None,
        }
    }

    pub fn to_value(&self) -> Value {
        match self {
            RpcId::Num(n) => json!(n),
            RpcId::Str(s) => json!(s),
        }
    }
}

/// 对端回的 JSON-RPC 错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn to_value(&self) -> Value {
        let mut m = serde_json::Map::new();
        m.insert("code".into(), json!(self.code));
        m.insert("message".into(), json!(self.message));
        if let Some(d) = &self.data {
            m.insert("data".into(), d.clone());
        }
        Value::Object(m)
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}（code={}）", self.message, self.code)
    }
}

/// 一条报文解码后的四种合法形态 + 一个"根本不是一个对象"的兜底通道。
#[derive(Debug, Clone, PartialEq)]
pub enum Frame {
    Request {
        id: RpcId,
        method: String,
        params: Value,
    },
    Notification {
        method: String,
        params: Value,
    },
    Response {
        id: RpcId,
        result: Value,
    },
    Error {
        id: RpcId,
        error: RpcError,
    },
    /// 解析失败**不崩**（§7.2 要求的 decode_failed 通道）：带有限长度的原文供诊断。
    DecodeFailed {
        raw_head: String,
        reason: String,
    },
}

/// 把一行文本解成 `Frame`。任何畸形都走 `DecodeFailed`，不 panic。
pub fn decode_frame(text: &str) -> Frame {
    let parsed: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => {
            return Frame::DecodeFailed {
                raw_head: clip(text, 240),
                reason: format!("JSON 解析失败：{e}"),
            }
        }
    };
    let obj = match parsed {
        Value::Object(o) => o,
        other => {
            return Frame::DecodeFailed {
                raw_head: clip(&other.to_string(), 240),
                reason: "报文不是 JSON 对象".into(),
            }
        }
    };
    let id = obj.get("id").and_then(RpcId::from_value);
    if let Some(method) = obj.get("method").and_then(Value::as_str) {
        let params = obj.get("params").cloned().unwrap_or_else(|| json!({}));
        return match id {
            Some(id) => Frame::Request {
                id,
                method: method.to_string(),
                params,
            },
            None => Frame::Notification {
                method: method.to_string(),
                params,
            },
        };
    }
    // 无 method → 响应。协议要求 id 必在；缺 id 的响应按畸形处理（不能凭空配一个请求）。
    let id = match id {
        Some(id) => id,
        None => {
            return Frame::DecodeFailed {
                raw_head: clip(text, 240),
                reason: "响应缺 id，无法配对".into(),
            }
        }
    };
    if let Some(err) = obj.get("error") {
        return Frame::Error {
            id,
            error: RpcError {
                code: err.get("code").and_then(Value::as_i64).unwrap_or(0),
                message: err
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("未知错误")
                    .to_string(),
                data: err.get("data").cloned(),
            },
        };
    }
    Frame::Response {
        id,
        result: obj.get("result").cloned().unwrap_or_else(|| json!({})),
    }
}

fn clip(s: &str, max_chars: usize) -> String {
    let mut it = s.chars();
    let taken: String = it.by_ref().take(max_chars).collect();
    if it.next().is_some() {
        format!("{taken}…")
    } else {
        taken
    }
}

/* ============================ 分帧（粘包 / 半行） ============================ */

/// 行流之上的**粘包 / 半行**分帧器。
///
/// 为什么 `BufReader::lines()` 之后还要这一层：不合规的 agent 会写**不带换行**的报文
/// （`{"a":1}` 后直接接 `{"b":2}`），此时 `lines()` 把两条合成一条交给我们；反过来一条报文
/// 也可能横跨两次交付。所以这里做的是"从文本流里切出**顶层 JSON 容器**"——
/// 括号计数 + 字符串态 + 转义态三者齐全（只裸数花括号会被字符串里的 `{` 骗到）。
#[derive(Debug)]
pub struct LineSplitter {
    buf: String,
    /// 单帧上限（默认 MAX_FRAME_BYTES）。测试里调小才能验到超限止损这条分支，
    /// 否则要先造出 8MB 报文才有意义。
    max_frame_bytes: usize,
    overflow_bytes: u64,
    dropped_frames: u64,
}

impl Default for LineSplitter {
    fn default() -> Self {
        Self {
            buf: String::new(),
            max_frame_bytes: MAX_FRAME_BYTES,
            overflow_bytes: 0,
            dropped_frames: 0,
        }
    }
}

impl LineSplitter {
    pub fn new() -> Self {
        Self::default()
    }

    /// 调小单帧上限（只为把超限止损这条分支测出来；生产路径用 new()）。
    pub fn with_max_frame_bytes(mut self, n: usize) -> Self {
        self.max_frame_bytes = n.max(1);
        self
    }

    /// 追加一段文本，返回此刻已完整的报文（0 条、1 条或多条都可能）。
    pub fn push(&mut self, chunk: &str) -> Vec<String> {
        self.buf.push_str(chunk);
        self.drain(false)
    }

    /// 流结束时吐出残留：半截报文会以 `DecodeFailed` 形态进诊断，而不是被静默吞掉。
    pub fn finish(&mut self) -> Vec<String> {
        self.drain(true)
    }

    pub fn overflow_bytes(&self) -> u64 {
        self.overflow_bytes
    }

    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames
    }

    fn drain(&mut self, flush_tail: bool) -> Vec<String> {
        let mut out = Vec::new();
        let mut consumed = 0usize;
        loop {
            let bytes = self.buf.as_bytes();
            let mut i = consumed;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= bytes.len() {
                consumed = i;
                break;
            }
            if bytes[i] == b'{' || bytes[i] == b'[' {
                match scan_container(bytes, i) {
                    Some(end) => {
                        out.push(self.buf[i..=end].to_string());
                        consumed = end + 1;
                    }
                    None => {
                        // 容器未闭合：超限就止损，否则等下一次 push。
                        if self.buf.len() - i > self.max_frame_bytes {
                            let dropped = self.buf.split_off(i);
                            self.buf.clear();
                            consumed = 0;
                            self.overflow_bytes += dropped.len() as u64;
                            self.dropped_frames += 1;
                            out.push(dropped); // 交给 decode_frame 判畸形
                            break;
                        }
                        consumed = i;
                        break;
                    }
                }
            } else {
                // 顶层出现非容器字符：吃到下一个容器开头单独成帧（必然 DecodeFailed）。
                let mut j = i;
                while j < bytes.len() && bytes[j] != b'{' && bytes[j] != b'[' {
                    j += 1;
                }
                out.push(self.buf[i..j].to_string());
                consumed = j;
            }
        }
        if flush_tail {
            let rest = self.buf[consumed..].trim().to_string();
            if !rest.is_empty() {
                out.push(rest);
            }
            self.buf.clear();
            consumed = 0;
        }
        if consumed > 0 {
            self.buf.drain(..consumed);
        }
        out
    }
}

/// 从 `start`（必为 `{` 或 `[`）找配对的闭合下标；未闭合返回 `None`。
fn scan_container(bytes: &[u8], start: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut in_str = false;
    let mut escaped = false;
    for (idx, &b) in bytes.iter().enumerate().skip(start) {
        if in_str {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_str = false;
            }
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'{' | b'[' => depth += 1,
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    None
}

/* ============================ 入站形态 ============================ */

/// 入站事件。**通知与反向请求走同一个队列**——这是"到达序"能被保证的前提：
/// 分成两个队列就没有谁先谁后的事实可言了。
#[derive(Debug, Clone, PartialEq)]
pub enum Inbound {
    Notification { method: String, params: Value },
    Request(IncomingRequest),
    /// 对端关管道 / 进程退出（崩溃恢复路径的唯一入口信号）。
    PeerClosed,
    /// 一条畸形报文（带尾巴进诊断，不把会话带崩）。
    Malformed { raw_head: String, reason: String },
}

#[derive(Debug, Clone, PartialEq)]
pub struct IncomingRequest {
    pub id: RpcId,
    pub method: String,
    pub params: Value,
}

/// 一条待宿主答复的 `session/request_permission`。
///
/// `option_kinds` 只做"native optionId → kind"的查表，**不改写、不重排 options**
/// （§4.5 的 T3 纪律：native option id 不改写，每个请求必须可拒）。
#[derive(Debug, Clone)]
pub struct PendingPermission {
    pub request: IncomingRequest,
    /// 请求里 `toolCall.kind`：D1 闸门只认 `"execute"`。
    pub tool_call_kind: String,
    pub option_kinds: HashMap<String, String>,
}

/* ============================ 路由 ============================ */

/// 出站请求登记 + 入站帧落地。**读任务独占 `ingest`**，
/// 于是"通知先于后续响应被应用"是结构性事实，不是时序运气。
pub struct AcpRouter {
    next_id: AtomicI64,
    pending: StdMutex<HashMap<RpcId, oneshot::Sender<Result<Value, RpcError>>>>,
    inbound_tx: UnboundedSender<Inbound>,
    decode_errors: AtomicI64,
}

impl AcpRouter {
    pub fn new(inbound_tx: UnboundedSender<Inbound>) -> Self {
        Self {
            next_id: AtomicI64::new(1),
            pending: StdMutex::new(HashMap::new()),
            inbound_tx,
            decode_errors: AtomicI64::new(0),
        }
    }

    /// 自增 id（从 1 起）。
    pub fn next_id(&self) -> RpcId {
        RpcId::Num(self.next_id.fetch_add(1, Ordering::Relaxed))
    }

    /// 登记待回请求并拿应答接收端。登记**必须**在写管道之前，
    /// 否则快 agent 的应答会在登记前到达而永久悬挂。
    pub fn register(&self, id: &RpcId) -> oneshot::Receiver<Result<Value, RpcError>> {
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.clone(), tx);
        rx
    }

    /// 放弃一个待回请求（超时 / 取消）：撤登记，避免 id 表无界增长。
    pub fn abandon(&self, id: &RpcId) {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
    }

    pub fn pending_count(&self) -> usize {
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn decode_errors(&self) -> i64 {
        self.decode_errors.load(Ordering::Relaxed)
    }

    /// 落地一帧。返回 `false` = 孤儿应答（找不到配对的请求），调用方可据此记诊断。
    pub fn ingest(&self, frame: Frame) -> bool {
        match frame {
            Frame::Response { id, result } => self.resolve(&id, Ok(result)),
            Frame::Error { id, error } => self.resolve(&id, Err(error)),
            Frame::Notification { method, params } => self
                .inbound_tx
                .send(Inbound::Notification { method, params })
                .is_ok(),
            Frame::Request {
                id,
                method,
                params,
            } => self
                .inbound_tx
                .send(Inbound::Request(IncomingRequest {
                    id,
                    method,
                    params,
                }))
                .is_ok(),
            Frame::DecodeFailed { raw_head, reason } => {
                self.decode_errors.fetch_add(1, Ordering::Relaxed);
                self.inbound_tx
                    .send(Inbound::Malformed { raw_head, reason })
                    .is_ok()
            }
        }
    }

    fn resolve(&self, id: &RpcId, outcome: Result<Value, RpcError>) -> bool {
        let tx = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
        match tx {
            Some(tx) => tx.send(outcome).is_ok(),
            None => false,
        }
    }

    /// 对端断开：挂起的请求全部按"对端已断"落地，别让调用方干等到超时。
    pub fn close(&self) {
        let _ = self.inbound_tx.send(Inbound::PeerClosed);
        let drained: Vec<_> = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .collect();
        for (_, tx) in drained {
            let _ = tx.send(Err(RpcError::new(
                error_code::INTERNAL_ERROR,
                "ACP 对端已关闭管道",
            )));
        }
    }
}

/* ============================ D1 闸门 ============================ */

/// 闸门判定结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    Deny(String),
}

impl Verdict {
    pub fn is_allow(&self) -> bool {
        matches!(self, Verdict::Allow)
    }

    pub fn deny_reason(&self) -> Option<&str> {
        match self {
            Verdict::Allow => None,
            Verdict::Deny(r) => Some(r.as_str()),
        }
    }
}

/// 一条闸门留痕（§2 红线 7"读也留痕"、§4.3"拒 + 记诊断"）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateAudit {
    pub action: &'static str,
    pub verdict: &'static str,
    pub subject: String,
    pub detail: String,
}

/// 已获批、尚未被 `terminal/create` 消费的额度上限。
///
/// 刻意取 1（而不是"攒够 N 个"）：D1 写的是"批准只覆盖本次 create，不给后续 create 复用"。
/// 允许攒多个就等于建了个进程内白名单——正是 §10-D1 明确否掉的东西。
const MAX_STANDING_EXECUTE_GRANTS: u32 = 1;

/// 宿主代执行闸门（§2 红线 7 的代码化）。
///
/// 纯状态机、无 async、无进程：四条判定都能脱离子进程单测；
/// `d1_gate_*` 端到端用例只是给它接上一个真 fixture。
#[derive(Debug)]
pub struct HostGate {
    session_cwd: PathBuf,
    execute_grants: u32,
    audits: Vec<GateAudit>,
    max_live_terminals: usize,
    max_unreleased_terminals: usize,
}

impl HostGate {
    pub fn new(session_cwd: impl Into<PathBuf>) -> Self {
        Self {
            session_cwd: session_cwd.into(),
            execute_grants: 0,
            audits: Vec::new(),
            max_live_terminals: MAX_LIVE_TERMINALS,
            max_unreleased_terminals: MAX_UNRELEASED_TERMINALS,
        }
    }

    pub fn session_cwd(&self) -> &Path {
        &self.session_cwd
    }

    pub fn audits(&self) -> Vec<GateAudit> {
        self.audits.clone()
    }

    pub fn execute_grants(&self) -> u32 {
        self.execute_grants
    }

    fn record(
        &mut self,
        action: &'static str,
        verdict: &'static str,
        subject: String,
        detail: String,
    ) {
        if self.audits.len() >= 512 {
            self.audits.remove(0);
        }
        self.audits.push(GateAudit {
            action,
            verdict,
            subject,
            detail,
        });
    }

    /// **闸门②**：`fs/write_text_file` 一律拒。
    ///
    /// "永远 Deny"不是偷懒而是定案本身：§2 红线 7 写的是"`fs/write_text_file` 在协议层
    /// 就不存在（收到也拒，并记诊断）"，§4.3 兜底条又要求"**不许静默成功**"。
    /// 本方法没有放行分支——将来谁想开写，必须连 `initialize_params` 的能力位一起改，
    /// 改完 `d1_gate_1_*` 两条用例就会红。
    pub fn decide_fs_write(&mut self, path: &str) -> Verdict {
        let reason = format!(
            "宿主不代写文件（方案 §2 红线 7 / §10-D1）：clientCapabilities 未广告 fs.writeTextFile，\
             收到的 fs/write_text_file(path={path}) 一律拒绝"
        );
        self.record(
            method::FS_WRITE_TEXT_FILE,
            "deny",
            path.to_string(),
            reason.clone(),
        );
        Verdict::Deny(reason)
    }

    /// **闸门③**：`terminal/create` 必须先有一条获批的 `kind:"execute"` permission，
    /// 且批准只覆盖本次 create。
    pub fn decide_terminal_create(&mut self, command: &str) -> Verdict {
        if self.execute_grants == 0 {
            let reason = format!(
                "terminal/create(command={command}) 被拒：没有已获批的 kind=execute permission，\
                 请先发 session/request_permission 并取得 allow_* 选择（§2 红线 7 / §10-D1）"
            );
            self.record(method::TERMINAL_CREATE, "deny", command.to_string(), reason.clone());
            return Verdict::Deny(reason);
        }
        self.execute_grants -= 1; // 一次性：用完即清，不留白名单
        self.record(method::TERMINAL_CREATE, "allow", command.to_string(), String::new());
        Verdict::Allow
    }

    /// 记录一次 permission 应答；只有 `execute` 类且用户确实同意才发额度。
    ///
    /// `allow_always` 与 `allow_once` **同等对待**（都只发 1 个额度）：§10-D1 第②点明写
    /// "用户即便点 allow_always，WorkDuo 侧不建白名单、不写 host_grant、不做任何持久化"。
    /// 判据出处另有 T3 `clientPolicy.ts:362`——非 execute 的同意**不开**终端额度。
    pub fn record_permission_outcome(
        &mut self,
        tool_call_kind: &str,
        selected_option_kind: Option<&str>,
    ) -> bool {
        let approved = selected_option_kind.is_some_and(|k| k.starts_with("allow"));
        let grants_execute = tool_call_kind == "execute";
        let subject = format!(
            "{tool_call_kind}/{}",
            selected_option_kind.unwrap_or("cancelled")
        );
        if approved && grants_execute {
            self.execute_grants = (self.execute_grants + 1).min(MAX_STANDING_EXECUTE_GRANTS);
            self.record(
                method::SESSION_REQUEST_PERMISSION,
                "grant",
                subject,
                String::new(),
            );
            return true;
        }
        let detail = if grants_execute {
            "用户已同意但工具类不是 execute：不开终端额度（T3 clientPolicy.ts:362 同款判据）"
        } else {
            "未同意（拒绝或取消）：不开终端额度"
        };
        self.record(
            method::SESSION_REQUEST_PERMISSION,
            if approved { "no_grant" } else { "deny" },
            subject,
            detail.to_string(),
        );
        false
    }

    /// **闸门④**：`fs/read_text_file` 硬限 session cwd 内。
    ///
    /// 两道判据按 §4.3 的顺序（先词法、后 resolve 再比前缀，参照
    /// `agent/engine/native/exec.rs:732` F009 的"resolve 后再判前缀"思路）：
    ///  1. 词法 `..` 上跳 → 直接拒。即使 `a/../b` resolve 后仍在 cwd 内也拒——
    ///     符号链接叠 `..` 在 Windows 上的 resolve 结果与直觉不符，宁可严；
    ///  2. resolve 后不在 cwd 前缀内（盘符绝对路径越界、符号链接逃逸）→ 拒。
    /// 放行时返回**已 resolve 的绝对路径**，读的就是这个，不给调用方二次拼接的机会。
    pub fn decide_fs_read(&mut self, raw_path: &str) -> Result<PathBuf, Verdict> {
        if raw_path.trim().is_empty() {
            return Err(self.deny_read(raw_path, "路径为空"));
        }
        if raw_path.contains('\0') {
            return Err(self.deny_read(raw_path, "路径含 NUL"));
        }
        if has_parent_component(raw_path) {
            return Err(self.deny_read(raw_path, "含 .. 上跳段（工作空间外路径不可访问）"));
        }
        let base = canonical_cwd(&self.session_cwd);
        let joined = if is_absolute_path(raw_path) {
            PathBuf::from(raw_path)
        } else {
            base.join(raw_path)
        };
        let resolved = best_effort_canonical(&joined);
        if !resolved.starts_with(&base) {
            return Err(self.deny_read(
                raw_path,
                &format!("resolve 后落在 session cwd 之外：{}", resolved.display()),
            ));
        }
        self.record(
            method::FS_READ_TEXT_FILE,
            "allow",
            raw_path.to_string(),
            String::new(),
        );
        Ok(resolved)
    }

    fn deny_read(&mut self, raw_path: &str, detail: &str) -> Verdict {
        let reason = format!("fs/read_text_file 越界拒绝：{detail}");
        self.record(
            method::FS_READ_TEXT_FILE,
            "deny",
            raw_path.to_string(),
            reason.clone(),
        );
        Verdict::Deny(reason)
    }

    /// 终端数量闸门（并发 / 未释放上限，量级照抄 T3 `clientTerminals.ts:18-20`）。
    pub fn decide_terminal_quota(&mut self, live: usize, unreleased: usize) -> Verdict {
        if unreleased >= self.max_unreleased_terminals {
            let r = format!(
                "terminal/create 被拒：未释放终端已达上限 {}",
                self.max_unreleased_terminals
            );
            self.record(method::TERMINAL_CREATE, "deny", "quota".into(), r.clone());
            return Verdict::Deny(r);
        }
        if live >= self.max_live_terminals {
            let r = format!(
                "terminal/create 被拒：并发终端已达上限 {}",
                self.max_live_terminals
            );
            self.record(method::TERMINAL_CREATE, "deny", "quota".into(), r.clone());
            return Verdict::Deny(r);
        }
        Verdict::Allow
    }
}

fn has_parent_component(raw: &str) -> bool {
    raw.split(['/', '\\']).any(|seg| seg == "..")
}

fn is_absolute_path(raw: &str) -> bool {
    Path::new(raw).is_absolute() || raw.starts_with(r"\\")
}

fn canonical_cwd(cwd: &Path) -> PathBuf {
    std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf())
}

/// 尽量拿到真实路径（吃掉符号链接与 `.`）；文件还不存在时退到"最近的已存在祖先 + 尾巴"。
fn best_effort_canonical(path: &Path) -> PathBuf {
    if let Ok(c) = std::fs::canonicalize(path) {
        return c;
    }
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = path;
    loop {
        if let Ok(c) = std::fs::canonicalize(cur) {
            let mut out = c;
            for seg in tail.iter().rev() {
                out.push(seg);
            }
            return out;
        }
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) => {
                tail.push(name.to_os_string());
                cur = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/* ============================ initialize 报文与应答 ============================ */

/// `initialize` 应答摘要（协商版本 + 能力 + 授权方法 + 原始应答）。
#[derive(Debug, Clone)]
pub struct InitializeSummary {
    /// **应答里的版本**，不是我方主张值（§4.3b：按应答版本分支解析）。
    pub protocol_version: u64,
    pub agent_capabilities: Value,
    pub auth_methods: Vec<Value>,
    pub agent_info: Option<Value>,
    pub raw: Value,
}

impl InitializeSummary {
    pub fn is_v1(&self) -> bool {
        self.protocol_version <= PROTOCOL_VERSION_V1
    }

    /// 是否走 v2 报文面。**未知版本一律按 v1 解析**（§4.3b 兼容矩阵落点原话），
    /// 所以这里是 `== V2` 而不是 `>= V2`——将来冒出 v3 时宁可退回已验的一代，
    /// 也不该拿没核对过的报文面去打。
    pub fn is_v2_surface(&self) -> bool {
        self.protocol_version == PROTOCOL_VERSION_V2
    }

    /// v1 才有 `session/load`（§4.3b 差异表；v2 已删）。
    pub fn supports_session_load(&self) -> bool {
        self.agent_capabilities
            .get("loadSession")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    pub fn supports_session_resume(&self) -> bool {
        self.session_capability("resume")
    }

    pub fn supports_session_close(&self) -> bool {
        self.session_capability("close")
    }

    /// 探测收尾第二步（§4.3「v2 遗漏补」：只 close 不 delete 会留悬挂会话）。
    pub fn supports_session_delete(&self) -> bool {
        self.session_capability("delete")
    }

    fn session_capability(&self, key: &str) -> bool {
        self.agent_capabilities
            .get("sessionCapabilities")
            .map(|sc| match sc {
                // 两种广告形态都要吃：对象 map（`{"resume":{}}`，schema 里的写法）
                // 与字符串数组（`["resume", …]`，方案 §3.3 示例里的写法）。
                Value::Object(m) => m.contains_key(key),
                Value::Array(a) => a.iter().any(|v| v.as_str() == Some(key)),
                _ => false,
            })
            .unwrap_or(false)
    }

    /// 运行期切 model/mode 用哪个方法：§4.3 订正后的正解是 **v1/v2 统一走
    /// `session/set_config_option`**，v1 专有方法只作兼容分支。
    pub fn config_switch_method(&self) -> &'static str {
        method::SESSION_SET_CONFIG_OPTION
    }

    /// v1 专有的运行期切 mode 老方法名；**v2 agent 上返回 None**（发过去就是打到不存在的方法）。
    pub fn v1_set_mode_method(&self) -> Option<&'static str> {
        if self.protocol_version == PROTOCOL_VERSION_V1 {
            Some(method::SESSION_SET_MODE)
        } else {
            None
        }
    }

    /// 续接该打哪条路（§4.6 的 ①②③④ 次序，**只看能力不看厂商名**）。
    pub fn resume_strategy(&self) -> ResumeStrategy {
        if self.is_v2_surface() {
            if self.supports_session_resume() {
                ResumeStrategy::SessionResume
            } else {
                ResumeStrategy::ReplayFrom
            }
        } else if self.supports_session_load() {
            ResumeStrategy::SessionLoadV1
        } else {
            ResumeStrategy::RebuildWithSummary
        }
    }
}

/// 会话续接策略（§4.6）。S2 的 `session_runner` 按这个分支挑方法，S1 只负责判出来。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeStrategy {
    /// v2 + 广告 resume → `session/resume`（不回放历史）
    SessionResume,
    /// v2 无 resume → 带 `replayFrom` 重放
    ReplayFrom,
    /// v1 + loadSession → `session/load`
    SessionLoadV1,
    /// 都不支持 → 重建会话 + 首帧附历史摘要
    RebuildWithSummary,
}

/// 按协议版本构造 `initialize` 的 params（**闸门①的产物**）。
///
/// 三条硬事实写死在这里：
/// 1. `protocolVersion` **必须是数字**——传字符串 Qoder CLI CN 直接报 Invalid params
///    （§3.3 注 / §4.1 第三条 / 附录 A，12-07 实测踩到）；
/// 2. `fs.writeTextFile` **不得为 true**（D1：写连能力位都不广告）；这里显式写 `false`
///    而不是省略，免得"缺省即允许"的歧义留给下一家 agent；
/// 3. v2 的 `ClientCapabilities` 里**没有 fs / terminal 字段**（`schema.gen.ts:5029` 对比
///    `schema-v1.gen.ts:5780`；fs/terminal 反向方法在 `rpc.ts:21-30` 归 `V1_CLIENT_METHODS`），
///    所以 v2 分支不发这两个键。§4.3b 差异表"fs 反向请求 v2 同名保留"讲的是**协议命名**，
///    不是 v2 还留着这两个能力位——照那行给 v2 塞 fs 字段会打出不合 schema 的报文。
pub fn initialize_params(protocol_version: u64) -> Value {
    let caps = if protocol_version == PROTOCOL_VERSION_V2 {
        json!({})
    } else {
        json!({
            "fs": { "readTextFile": true, "writeTextFile": false },
            "terminal": true,
        })
    };
    json!({
        "protocolVersion": protocol_version,
        "clientCapabilities": caps,
        "clientInfo": { "name": "work-duo", "version": env!("CARGO_PKG_VERSION") },
    })
}

/// `clientCapabilities` 是否广告了 fs 写（闸门①的**可复用判据**，S2/S5 也该拿它做回归）。
pub fn fs_write_advertised(client_capabilities: &Value) -> bool {
    client_capabilities
        .get("fs")
        .and_then(|fs| fs.get("writeTextFile"))
        .and_then(Value::as_bool)
        == Some(true)
}

/// `stopReason` 的分版本解析结果（§4.3 订正：v1 封闭五态 / v2 开放串）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    /// 表内合法值（v1 五态之一，或 v2 的任意串）。
    Known(String),
    /// **v1 才可能出现**：表外值。调用方应记诊断，不能当合法终态（translator 的 error 分支）。
    OutOfTable(String),
    /// 应答里没带 stopReason。
    Missing,
}

pub fn parse_stop_reason(value: Option<&Value>, protocol_version: u64) -> StopReason {
    let raw = match value.and_then(Value::as_str) {
        Some(s) if !s.trim().is_empty() => s.to_string(),
        _ => return StopReason::Missing,
    };
    if protocol_version == PROTOCOL_VERSION_V1 && !V1_STOP_REASONS.contains(&raw.as_str()) {
        return StopReason::OutOfTable(raw);
    }
    StopReason::Known(raw)
}

/// 解析 initialize 应答（v1 / v2 共用：这三组字段名两代一致，见 §4.3b 差异表）。
/// 未知版本按 v1 解析 + 未知字段透传不崩（§4.3b 兼容矩阵落点，原句不变）。
pub fn parse_initialize_response(raw: &Value) -> InitializeSummary {
    let protocol_version = raw
        .get("protocolVersion")
        .and_then(Value::as_u64)
        .unwrap_or(PROTOCOL_VERSION_V1);
    InitializeSummary {
        protocol_version,
        agent_capabilities: raw
            .get("agentCapabilities")
            .cloned()
            .filter(|v| !v.is_null())
            .unwrap_or_else(|| json!({})),
        auth_methods: raw
            .get("authMethods")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        agent_info: raw
            .get("agentInfo")
            .cloned()
            .filter(|v| !v.is_null()),
        raw: raw.clone(),
    }
}

/* ============================ 探测（打到最终执行体） ============================ */

/// 探测结论的证据来源（§6 S1 的实测教训条：**`--help` 未命中 ACP 字样时必须补一次真实
/// `initialize`**，只查包装命令的 help 会误判"不支持"——2026-12-05 误判实录）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeEvidence {
    /// help 文本命中且握手也通（最强）
    Both,
    /// 只有 help 命中（握手未通：包装命令的典型形态）
    HelpTextOnly,
    /// help 没命中但握手通了（**方案点名的误判形态**，界面上要显式说出来）
    HandshakeOnly,
    /// 两样都不成立
    None,
}

#[derive(Debug, Clone)]
pub struct ProbeReport {
    pub help_scanned: bool,
    pub help_mentions_acp: bool,
    pub help_excerpt: String,
    pub handshake: Option<InitializeSummary>,
    pub handshake_error: Option<String>,
}

impl ProbeReport {
    /// 双向确认后才写"不支持"（§4.1 / §7.2 原话）。
    pub fn acp_supported(&self) -> bool {
        self.help_mentions_acp || self.handshake.is_some()
    }

    pub fn evidence(&self) -> ProbeEvidence {
        match (self.help_mentions_acp, self.handshake.as_ref()) {
            (true, Some(_)) => ProbeEvidence::Both,
            (true, None) => ProbeEvidence::HelpTextOnly,
            (false, Some(_)) => ProbeEvidence::HandshakeOnly,
            (false, None) => ProbeEvidence::None,
        }
    }

    /// 应答里出现 agentInfo 或 agentCapabilities 即算支持（§7.2 判据原文）。
    pub fn handshake_admits_acp(&self) -> bool {
        self.handshake
            .as_ref()
            .map(|s| s.agent_info.is_some() || !s.agent_capabilities.is_null())
            .unwrap_or(false)
    }
}

/// `--help` 文本里算"提到 ACP"的标记（小写匹配）。
const ACP_HELP_MARKERS: [&str; 3] = ["--acp", "acp", "agentclientprotocol"];

/// 探测候选条目：先跑 `program args --help` 扫文本，未命中 ACP 字样再补一次真握手。
///
/// 两条都做（而不是命中就短路），因为 help 命中**不代表**握手能通（CodeBuddy 2.188.1
/// 就是"flag 存在性实测过、ACP 握手未验"，附录 A 明写"有 flag ≠ 握手通"）。
pub async fn probe_acp(spec: &SpawnSpec) -> ProbeReport {
    let mut report = ProbeReport {
        help_scanned: false,
        help_mentions_acp: false,
        help_excerpt: String::new(),
        handshake: None,
        handshake_error: None,
    };

    // —— 1) help 文本扫描（复用终端执行体：stdin 不接、stdout+stderr 合环）——
    let mut help_spec = spec.clone();
    help_spec.args.push("--help".into());
    match spawn_terminal(&help_spec, STDERR_CAP_FOR_PROBE) {
        Ok(term) => {
            let handle = term.handle();
            let _ = handle.wait_exit(Duration::from_secs(20)).await;
            let text = term.output_ring().snapshot();
            let lower = text.to_lowercase();
            report.help_excerpt = clip(&text, 4000);
            report.help_scanned = true;
            report.help_mentions_acp = ACP_HELP_MARKERS.iter().any(|m| lower.contains(m));
        }
        Err(e) => {
            report.help_excerpt = e;
        }
    }

    // —— 2) 真实 initialize（help 未命中时必须做；命中了也做，用来证伪"有 flag ≠ 握手通"）——
    match spawn_and_initialize(spec).await {
        Ok(summary) => report.handshake = Some(summary),
        Err(e) => report.handshake_error = Some(e),
    }
    report
}

const STDERR_CAP_FOR_PROBE: usize = 256 * 1024;

/// 拉一次进程、只跑 `initialize`、拿完应答就杀——`cli_handshake`（§4.7）与探测共用。
pub async fn spawn_and_initialize(spec: &SpawnSpec) -> Result<InitializeSummary, String> {
    let mut proc = AgentProcess::spawn(spec)?;
    let gate = Arc::new(TokioMutex::new(HostGate::new(
        spec.cwd.clone().unwrap_or_else(|| std::env::current_dir().unwrap_or_default()),
    )));
    let client = AcpClient::attach(&mut proc, gate)?;
    let outcome = client.initialize().await;
    client.shutdown(None).await;
    match outcome {
        Ok(s) => Ok(s),
        Err(e) => Err(format!("initialize 握手失败：{e}")),
    }
}

/* ============================ 客户端 ============================ */

/// `pump` 的行为开关。
#[derive(Debug, Clone)]
pub struct PumpOptions {
    /// 连续这么久没新事件就返回（测试驱动用；S2 用 `run_until_closed`）。
    pub quiet: Duration,
    /// 单次最多处理多少事件（防御无界循环）。
    pub max_events: usize,
    /// 自动应答 permission 的 optionId（`None` = 只上抛不答）。
    ///
    /// 这是 S1 的**测试替身**：真实链路里这一格由审批卡填（B18 接 `hitl/approval.rs`）。
    /// 刻意保留"上抛 + 由外部答"的正路，`auto_answer` 只走测试，不在生产路径上出现。
    pub auto_answer: Option<String>,
}

impl Default for PumpOptions {
    fn default() -> Self {
        Self {
            quiet: Duration::from_millis(400),
            max_events: 4096,
            auto_answer: None,
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct PumpReport {
    pub events: usize,
    pub notifications: usize,
    pub reverse_requests: usize,
    pub permissions: usize,
    pub malformed: usize,
    pub closed: bool,
}

/// 一个跑在 `AgentProcess` 上的 ACP 客户端。
pub struct AcpClient {
    writer: Arc<TokioMutex<Option<tokio::process::ChildStdin>>>,
    router: Arc<AcpRouter>,
    gate: Arc<TokioMutex<HostGate>>,
    process: ProcessHandle,
    stderr: ByteRing,
    /// 入站队列。放在 `TokioMutex` 里是为了让 `pump(&self)` 与 `request(&self)`
    /// 能同时在 `tokio::join!` 里跑——反向请求的应答必须和 prompt 应答并发推进，
    /// 否则 fixture 等宿主答 `fs/read` 而宿主等 agent 答 prompt，直接互锁。
    inbound: TokioMutex<UnboundedReceiver<Inbound>>,
    update_tx: UnboundedSender<(String, Value)>,
    updates: TokioMutex<UnboundedReceiver<(String, Value)>>,
    permission_tx: UnboundedSender<PendingPermission>,
    permissions: TokioMutex<UnboundedReceiver<PendingPermission>>,
    terminals: Arc<TokioMutex<HashMap<String, TerminalProcess>>>,
    terminal_handles: Arc<TokioMutex<HashMap<String, TerminalHandle>>>,
    next_terminal_id: AtomicI64,
    peer_closed: Arc<AtomicBool>,
    /// 已应答过的反向请求数（诊断：闸门拦下了多少次）。
    denied_reverse_requests: Arc<AtomicU64>,
    permission_seq: Arc<AtomicU64>,
}

impl AcpClient {
    /// 接管进程管道并起读任务。**读任务是唯一碰 stdout 的人**——顺序语义靠这一点保证。
    pub fn attach(
        proc: &mut AgentProcess,
        gate: Arc<TokioMutex<HostGate>>,
    ) -> Result<Self, String> {
        let mut stdout = proc
            .take_stdout()
            .ok_or_else(|| "stdout 已被取走：一个进程只能接一个 AcpClient".to_string())?;
        let (inbound_tx, inbound_rx) = mpsc::unbounded_channel::<Inbound>();
        let (update_tx, update_rx) = mpsc::unbounded_channel::<(String, Value)>();
        let (permission_tx, permission_rx) = mpsc::unbounded_channel::<PendingPermission>();
        let router = Arc::new(AcpRouter::new(inbound_tx));
        let peer_closed = Arc::new(AtomicBool::new(false));
        let writer = proc.writer();

        {
            let router = router.clone();
            let peer_closed = peer_closed.clone();
            tokio::spawn(async move {
                let mut splitter = LineSplitter::new();
                loop {
                    match stdout.recv().await {
                        Some(line) => {
                            for frame_text in splitter.push(&line) {
                                router.ingest(decode_frame(&frame_text));
                            }
                        }
                        None => {
                            for frame_text in splitter.finish() {
                                router.ingest(decode_frame(&frame_text));
                            }
                            peer_closed.store(true, Ordering::Relaxed);
                            router.close();
                            break;
                        }
                    }
                }
            });
        }

        Ok(Self {
            writer,
            router,
            gate,
            process: proc.handle(),
            stderr: proc.stderr_ring(),
            inbound: TokioMutex::new(inbound_rx),
            update_tx,
            updates: TokioMutex::new(update_rx),
            permission_tx,
            permissions: TokioMutex::new(permission_rx),
            terminals: Arc::new(TokioMutex::new(HashMap::new())),
            terminal_handles: Arc::new(TokioMutex::new(HashMap::new())),
            next_terminal_id: AtomicI64::new(1),
            peer_closed,
            denied_reverse_requests: Arc::new(AtomicU64::new(0)),
            permission_seq: Arc::new(AtomicU64::new(0)),
        })
    }

    /// 闸门句柄（B18 取留痕 / 断言额度用；测试同样走这里）。
    pub fn gate(&self) -> &Arc<TokioMutex<HostGate>> {
        &self.gate
    }

    pub fn process(&self) -> &ProcessHandle {
        &self.process
    }

    pub fn stderr_ring(&self) -> &ByteRing {
        &self.stderr
    }

    pub fn peer_closed(&self) -> bool {
        self.peer_closed.load(Ordering::Relaxed)
    }

    pub fn denied_reverse_requests(&self) -> u64 {
        self.denied_reverse_requests.load(Ordering::Relaxed)
    }

    /// 托管终端注册表（诊断与用例断言用：被拒的 create 不该在这里留条目）。
    pub fn terminals(&self) -> &Arc<TokioMutex<HashMap<String, TerminalProcess>>> {
        &self.terminals
    }

    /// 上抛给宿主的 permission 条数 = 本层没有自行点头的证据。
    pub fn permission_escalated(&self) -> u64 {
        self.permission_seq.load(Ordering::Relaxed)
    }

    /* ---------- 入站消费 ---------- */

    /// 取下一条入站事件（顺序队列头）。`None` = 对端已断且队列排空。
    pub async fn next_inbound(&self) -> Option<Inbound> {
        self.inbound.lock().await.recv().await
    }

    pub async fn next_update(&self) -> Option<(String, Value)> {
        self.updates.lock().await.recv().await
    }

    pub async fn next_permission(&self) -> Option<PendingPermission> {
        self.permissions.lock().await.recv().await
    }

    /// 驱动入站队列直到"安静"：反向请求就地应答，通知/permission 转进各自队列。
    ///
    /// S1 用它做测试驱动；S2 的会话循环改成自己的 `select!`（要掺入用户取消与超时）。
    pub async fn pump(&self, opts: &PumpOptions) -> PumpReport {
        let mut rep = PumpReport::default();
        loop {
            if rep.events >= opts.max_events {
                break;
            }
            let ev = match tokio::time::timeout(opts.quiet, self.next_inbound()).await {
                Ok(Some(ev)) => ev,
                Ok(None) => {
                    rep.closed = true;
                    break;
                }
                Err(_quiet) => break,
            };
            rep.events += 1;
            match ev {
                Inbound::PeerClosed => {
                    rep.closed = true;
                    break;
                }
                Inbound::Notification { method, params } => {
                    rep.notifications += 1;
                    let _ = self.update_tx.send((method, params));
                }
                Inbound::Malformed { raw_head, reason } => {
                    rep.malformed += 1;
                    tracing::warn!(
                        "[agent] acp 畸形报文（跳过，不崩）：{reason}｜原文前 240 字：{raw_head}"
                    );
                }
                Inbound::Request(req) => {
                    rep.reverse_requests += 1;
                    if req.method == method::SESSION_REQUEST_PERMISSION {
                        rep.permissions += 1;
                        let perm = build_pending_permission(&req);
                        let answered = if let Some(option_id) = &opts.auto_answer {
                            self.answer_permission(&perm, Some(option_id)).await.is_ok()
                        } else {
                            false
                        };
                        if !answered {
                            self.permission_seq.fetch_add(1, Ordering::Relaxed);
                            let _ = self.permission_tx.send(perm);
                        }
                        continue;
                    }
                    match self.handle_reverse_request(&req).await {
                        ReverseReply::Deferred => {}
                        ReverseReply::Reply(outcome) => {
                            if outcome.is_err() {
                                self.denied_reverse_requests.fetch_add(1, Ordering::Relaxed);
                            }
                            if let Err(e) = self.respond(&req.id, outcome).await {
                                tracing::warn!("[agent] acp 反向请求应答失败：{e}");
                            }
                        }
                    }
                }
            }
        }
        rep
    }

    /* ---------- 出站 ---------- */

    /// 写一条请求并等应答；超时即撤销登记，绝不留悬挂 id。
    pub async fn request(
        &self,
        method_name: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, RpcError> {
        let id = self.router.next_id();
        let rx = self.router.register(&id);
        let envelope = json!({
            "jsonrpc": "2.0",
            "id": id.to_value(),
            "method": method_name,
            "params": params,
        });
        if let Err(e) = self.write_frame(&envelope).await {
            self.router.abandon(&id);
            return Err(RpcError::new(error_code::INTERNAL_ERROR, e));
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(_canceled)) => {
                self.router.abandon(&id);
                Err(RpcError::new(
                    error_code::INTERNAL_ERROR,
                    "应答通道被关闭（进程已退出）",
                ))
            }
            Err(_elapsed) => {
                self.router.abandon(&id);
                Err(RpcError::new(
                    error_code::INTERNAL_ERROR,
                    format!("{method_name} 等待应答超时（{}s）", timeout.as_secs()),
                ))
            }
        }
    }

    /// 发通知（无 id、不等应答）。
    pub async fn notify(&self, method_name: &str, params: Value) -> Result<(), String> {
        let envelope = json!({
            "jsonrpc": "2.0",
            "method": method_name,
            "params": params,
        });
        self.write_frame(&envelope).await
    }

    /// 应答对端的反向请求。
    pub async fn respond(&self, id: &RpcId, outcome: Result<Value, RpcError>) -> Result<(), String> {
        let envelope = match outcome {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id.to_value(), "result": result }),
            Err(err) => json!({ "jsonrpc": "2.0", "id": id.to_value(), "error": err.to_value() }),
        };
        self.write_frame(&envelope).await
    }

    async fn write_frame(&self, envelope: &Value) -> Result<(), String> {
        let text = serde_json::to_string(envelope)
            .map_err(|e| format!("报文序列化失败：{e}"))?;
        let mut guard = self.writer.lock().await;
        let stdin = guard
            .as_mut()
            .ok_or_else(|| "stdin 已被宿主关闭（会话在收尾），写不进去".to_string())?;
        stdin
            .write_all(text.as_bytes())
            .await
            .map_err(|e| format!("写 stdin 失败（对端可能已退出）：{e}"))?;
        stdin
            .write_all(b"\n")
            .await
            .map_err(|e| format!("写 stdin 失败：{e}"))?;
        stdin
            .flush()
            .await
            .map_err(|e| format!("flush stdin 失败：{e}"))?;
        Ok(())
    }

    /* ---------- 方法面（§4.3 订正后的名单） ---------- */

    /// 握手。闸门①在这条路径上是"真发出去的报文"决定的——所以 fixture 会把收到的
    /// params 回显进 `_meta`，测试因此能从**对端视角**再验一次（不只看我方以为发了什么）。
    pub async fn initialize(&self) -> Result<InitializeSummary, RpcError> {
        self.initialize_with_version(OFFERED_PROTOCOL_VERSION).await
    }

    /// 按指定版本主张握手。默认走 `initialize()`（主张 v2）；只有条目要求"必须以 v1 发起"时
    /// 才显式传 v1——v1 的 `clientCapabilities` 报文形状与 v2 不同（见 `initialize_params`），
    /// 不接一条真发出去的路径，闸门①在 v1 形状上就只是纸面断言。
    pub async fn initialize_with_version(
        &self,
        protocol_version: u64,
    ) -> Result<InitializeSummary, RpcError> {
        let params = initialize_params(protocol_version);
        let raw = self.request(method::INITIALIZE, params, HANDSHAKE_TIMEOUT).await?;
        Ok(parse_initialize_response(&raw))
    }

    /// v2 把授权挪到 `auth/login`（`meta.gen.ts` 的 `auth_login`），v1 用 `authenticate`。
    pub async fn authenticate(
        &self,
        method_id: &str,
        protocol_version: u64,
    ) -> Result<Value, RpcError> {
        let name = if protocol_version == PROTOCOL_VERSION_V2 {
            method::AUTH_LOGIN
        } else {
            method::AUTHENTICATE
        };
        self.request(name, json!({ "methodId": method_id }), HANDSHAKE_TIMEOUT)
            .await
    }

    pub async fn session_new(&self, cwd: &Path) -> Result<Value, RpcError> {
        self.request(
            method::SESSION_NEW,
            json!({ "cwd": cwd.to_string_lossy(), "mcpServers": [] }),
            HANDSHAKE_TIMEOUT,
        )
        .await
    }

    /// 带 `replayFrom` 的 v2 会话续接（§4.3b：v2 删了 `session/load` 改这个）。
    pub async fn session_new_with_replay(
        &self,
        cwd: &Path,
        session_id: &str,
        replay_from: Value,
    ) -> Result<Value, RpcError> {
        self.request(
            method::SESSION_NEW,
            json!({
                "cwd": cwd.to_string_lossy(),
                "mcpServers": [],
                "sessionId": session_id,
                "replayFrom": replay_from,
            }),
            HANDSHAKE_TIMEOUT,
        )
        .await
    }

    pub async fn session_prompt(
        &self,
        session_id: &str,
        prompt: Vec<Value>,
        timeout: Duration,
    ) -> Result<Value, RpcError> {
        self.request(
            method::SESSION_PROMPT,
            json!({ "sessionId": session_id, "prompt": prompt }),
            timeout,
        )
        .await
    }

    /// 停止当前轮（通知，不等应答）。
    pub async fn session_cancel(&self, session_id: &str) -> Result<(), String> {
        self.notify(method::SESSION_CANCEL, json!({ "sessionId": session_id }))
            .await
    }

    /// 运行期切 model / mode：**v1、v2 都走这一个方法**（§4.3 订正后的正解）。
    pub async fn session_set_config_option(
        &self,
        session_id: &str,
        config_id: &str,
        value: Value,
    ) -> Result<Value, RpcError> {
        self.request(
            method::SESSION_SET_CONFIG_OPTION,
            json!({ "sessionId": session_id, "configId": config_id, "value": value }),
            HANDSHAKE_TIMEOUT,
        )
        .await
    }

    /// v1 专有：会话续接。**v2 上发它等于打到不存在的方法**（§4.6 订正）。
    pub async fn session_load_v1(&self, session_id: &str, cwd: &Path) -> Result<Value, RpcError> {
        self.request(
            method::SESSION_LOAD,
            json!({
                "sessionId": session_id,
                "cwd": cwd.to_string_lossy(),
                "mcpServers": []
            }),
            HANDSHAKE_TIMEOUT,
        )
        .await
    }

    /// 探测收尾第一步。§4.3「v2 遗漏补」：close 之后还要 delete 才真不留悬挂会话。
    pub async fn session_close(&self, session_id: &str) -> Result<Value, RpcError> {
        self.request(
            method::SESSION_CLOSE,
            json!({ "sessionId": session_id }),
            HANDSHAKE_TIMEOUT,
        )
        .await
    }

    pub async fn session_delete(&self, session_id: &str) -> Result<Value, RpcError> {
        self.request(
            method::SESSION_DELETE,
            json!({ "sessionId": session_id }),
            HANDSHAKE_TIMEOUT,
        )
        .await
    }

    /// 按能力位收尾，回显实际打了哪些方法（§6 S1「探测会话用完即删」的可执行形态）。
    /// `close → delete`，且 **delete 仅在 capability 声明时调**（§4.3 原文约束）。
    pub async fn teardown_probe_session(
        &self,
        session_id: &str,
        summary: &InitializeSummary,
    ) -> Vec<String> {
        let mut done = Vec::new();
        if self.session_close(session_id).await.is_ok() {
            done.push(method::SESSION_CLOSE.to_string());
        }
        if summary.supports_session_delete()
            && self.session_delete(session_id).await.is_ok()
        {
            done.push(method::SESSION_DELETE.to_string());
        }
        done
    }

    /* ---------- 反向请求 ---------- */

    /// 回答一条 permission：写应答帧 + 按 D1 回填终端额度。
    ///
    /// `option_id = None` 对应"取消"（协议里是 `outcome:"cancelled"`），
    /// 与"选了某个 reject 选项"是两件事，两者都不发额度。
    pub async fn answer_permission(
        &self,
        perm: &PendingPermission,
        option_id: Option<&str>,
    ) -> Result<(), String> {
        let option_kind = option_id.and_then(|id| perm.option_kinds.get(id).map(|s| s.as_str()));
        self.gate
            .lock()
            .await
            .record_permission_outcome(&perm.tool_call_kind, option_kind);
        let outcome = match option_id {
            Some(id) => json!({ "outcome": "selected", "optionId": id }),
            None => json!({ "outcome": "cancelled" }),
        };
        self.respond(&perm.request.id, Ok(json!({ "outcome": outcome })))
            .await
    }

    /// 会话结束：`session/cancel` → 关 stdin → 杀树。
    ///
    /// 顺序刻意：附录 A 的实测语义下关 stdin 是**优雅**关停，杀树是兜底；
    /// 反过来做等于每次收尾都 force kill。托管终端跟着一起杀，
    /// 否则 CLI 死了、它要的终端进程还在跑（红线 1 的"无孤儿"要求）。
    pub async fn shutdown(&self, session_id: Option<&str>) {
        if let Some(sid) = session_id {
            let _ = self.session_cancel(sid).await;
        }
        let live: Vec<TerminalProcess> = {
            let mut g = self.terminals.lock().await;
            g.drain().map(|(_, t)| t).collect()
        };
        for t in live {
            t.kill().await;
        }
        self.terminal_handles.lock().await.clear();
        // 先优雅关停（丢句柄 = 对端看到 EOF），再杀树兜底。
        let taken = { self.writer.lock().await.take() };
        if let Some(mut handle) = taken {
            let _ = handle.flush().await;
            drop(handle);
        }
        self.process.kill_tree().await;
    }

    /// 反向请求的判定与应答体构造（fs / terminal 两类在此落地）。
    async fn handle_reverse_request(&self, req: &IncomingRequest) -> ReverseReply {
        match req.method.as_str() {
            // —— 闸门②：写一律拒，回 method-not-found 语义（§4.3 兜底条）——
            method::FS_WRITE_TEXT_FILE => {
                let path = path_of(&req.params);
                let verdict = self.gate.lock().await.decide_fs_write(&path);
                ReverseReply::Reply(Err(RpcError::new(
                    error_code::METHOD_NOT_FOUND,
                    verdict
                        .deny_reason()
                        .unwrap_or("宿主不实现 fs/write_text_file")
                        .to_string(),
                )))
            }
            // —— 闸门④：读硬限 session cwd 内 ——
            method::FS_READ_TEXT_FILE => {
                let path = path_of(&req.params);
                let decided = self.gate.lock().await.decide_fs_read(&path);
                ReverseReply::Reply(match decided {
                    Ok(target) => match std::fs::read_to_string(&target) {
                        Ok(content) => Ok(json!({ "content": content })),
                        Err(e) => Err(RpcError::new(
                            error_code::INTERNAL_ERROR,
                            format!("读文件失败：{e}"),
                        )),
                    },
                    Err(Verdict::Deny(reason)) => {
                        Err(RpcError::new(error_code::INVALID_PARAMS, reason))
                    }
                    Err(Verdict::Allow) => Err(RpcError::new(
                        error_code::INTERNAL_ERROR,
                        "闸门状态异常：decide_fs_read 不应返回 Allow".to_string(),
                    )),
                })
            }
            // —— 闸门③：create 必须先有获批的 execute permission ——
            method::TERMINAL_CREATE => ReverseReply::Reply(self.handle_terminal_create(req).await),
            method::TERMINAL_OUTPUT => {
                let id = terminal_id_of(&req.params);
                match self.terminals.lock().await.get(&id) {
                    Some(t) => ReverseReply::Reply(Ok(t.output_envelope())),
                    None => ReverseReply::Reply(Err(unknown_terminal(&id))),
                }
            }
            method::TERMINAL_WAIT_FOR_EXIT => {
                let id = terminal_id_of(&req.params);
                let handle = self
                    .terminal_handles
                    .lock()
                    .await
                    .get(&id)
                    .cloned();
                match handle {
                    None => ReverseReply::Reply(Err(unknown_terminal(&id))),
                    Some(h) => {
                        // 不在注册表锁里等：wait_for_exit 可能几分钟，其间别的终端要能查。
                        let code = h.wait_exit(Duration::from_secs(600)).await;
                        ReverseReply::Reply(Ok(json!({ "exitCode": code })))
                    }
                }
            }
            method::TERMINAL_KILL => {
                let id = terminal_id_of(&req.params);
                let handle = self
                    .terminal_handles
                    .lock()
                    .await
                    .get(&id)
                    .cloned();
                match handle {
                    Some(h) => {
                        h.kill().await;
                        ReverseReply::Reply(Ok(json!({})))
                    }
                    None => ReverseReply::Reply(Err(unknown_terminal(&id))),
                }
            }
            method::TERMINAL_RELEASE => {
                let id = terminal_id_of(&req.params);
                let removed = self.terminals.lock().await.remove(&id);
                self.terminal_handles.lock().await.remove(&id);
                match removed {
                    Some(t) => {
                        t.kill().await;
                        ReverseReply::Reply(Ok(json!({})))
                    }
                    None => ReverseReply::Reply(Err(unknown_terminal(&id))),
                }
            }
            // —— permission：本方法不答，交给宿主（审批卡是 B18 的活）——
            method::SESSION_REQUEST_PERMISSION => ReverseReply::Deferred,
            other => ReverseReply::Reply(Err(RpcError::new(
                error_code::METHOD_NOT_FOUND,
                format!("work-duo 未实现该反向请求：{other}"),
            ))),
        }
    }

    async fn handle_terminal_create(&self, req: &IncomingRequest) -> Result<Value, RpcError> {
        let command = req
            .params
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if command.trim().is_empty() {
            return Err(RpcError::new(
                error_code::INVALID_PARAMS,
                "terminal/create 缺少 command",
            ));
        }
        // 闸门③本体。
        let verdict = self.gate.lock().await.decide_terminal_create(&command);
        if let Verdict::Deny(reason) = verdict {
            return Err(RpcError::new(error_code::INTERNAL_ERROR, reason));
        }
        // 配额闸门。额度已被消费，超限时**不回补**（宁少不多）。
        let live = self.terminals.lock().await.len();
        let quota = self
            .gate
            .lock()
            .await
            .decide_terminal_quota(live, live);
        if let Verdict::Deny(reason) = quota {
            return Err(RpcError::new(error_code::INTERNAL_ERROR, reason));
        }

        let mut args: Vec<String> = req
            .params
            .get("args")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| match v {
                        Value::String(s) => Some(s.clone()),
                        other => Some(other.to_string()),
                    })
                    .collect()
            })
            .unwrap_or_default();
        // node 型命令在 fixture 里用 ["-e", script]；args 里带 JSON 字符串时原样传（不展开）。
        if args.len() == 1 && args[0].trim_start().starts_with('[') {
            if let Ok(Value::Array(list)) = serde_json::from_str::<Value>(&args[0]) {
                args = list
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect();
            }
        }
        let mut spec = SpawnSpec::new(command, args);
        match req.params.get("cwd").and_then(Value::as_str) {
            Some(dir) => spec = spec.with_cwd(dir),
            None => {
                let cwd = self.gate.lock().await.session_cwd().to_path_buf();
                spec = spec.with_cwd(cwd);
            }
        }
        if let Some(Value::Array(env)) = req.params.get("env") {
            for pair in env {
                if let (Some(k), Some(v)) = (
                    pair.get("name").and_then(Value::as_str),
                    pair.get("value").and_then(Value::as_str),
                ) {
                    spec = spec.with_env(k, v);
                }
            }
        }
        let want = req
            .params
            .get("outputByteLimit")
            .and_then(Value::as_u64)
            .map(|n| (n as usize).min(TERMINAL_OUTPUT_CAPACITY))
            .unwrap_or(TERMINAL_DEFAULT_OUTPUT_BYTES.min(TERMINAL_OUTPUT_CAPACITY));

        let terminal =
            spawn_terminal(&spec, want).map_err(|e| RpcError::new(error_code::INTERNAL_ERROR, e))?;
        let id = format!("term-{}", self.next_terminal_id.fetch_add(1, Ordering::Relaxed));
        let handle = terminal.handle();
        self.terminals.lock().await.insert(id.clone(), terminal);
        self.terminal_handles.lock().await.insert(id.clone(), handle);
        Ok(json!({ "terminalId": id }))
    }
}

enum ReverseReply {
    /// 本层不答（permission 等外部来答），**不许静默吞掉**——由 `pump` 决定去向。
    Deferred,
    Reply(Result<Value, RpcError>),
}

fn path_of(params: &Value) -> String {
    params
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn terminal_id_of(params: &Value) -> String {
    params
        .get("terminalId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn unknown_terminal(id: &str) -> RpcError {
    RpcError::new(error_code::INVALID_PARAMS, format!("未知 terminalId：{id}"))
}

fn build_pending_permission(req: &IncomingRequest) -> PendingPermission {
    let tool_call_kind = req
        .params
        .get("toolCall")
        .and_then(|tc| tc.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mut option_kinds = HashMap::new();
    if let Some(Value::Array(opts)) = req.params.get("options") {
        for o in opts {
            if let (Some(id), Some(kind)) = (
                o.get("optionId").and_then(Value::as_str),
                o.get("kind").and_then(Value::as_str),
            ) {
                option_kinds.insert(id.to_string(), kind.to_string());
            }
        }
    }
    PendingPermission {
        request: req.clone(),
        tool_call_kind,
        option_kinds,
    }
}

/* ============================ 单元测试 + 闸门用例 ============================ */

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::cli::process::tests::fake_agent_path;
    use std::sync::atomic::AtomicU64;

    /* ---------- 测试脚手架 ---------- */

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    /// `work-duo` 的 crate 根是私有 `mod agent;`，S1 又没有生产调用点，
    /// 于是这些"给后批用的对外面"在本轮唯一消费者就是测试。
    /// 生产侧接线见 handoff_1207_B17.md 的「给 B18 的接口说明」。
    struct TempTree {
        root: PathBuf,
    }

    impl TempTree {
        fn new(tag: &str) -> Self {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "workduo-cli-{}-{tag}-{seq}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&root);
            let cwd = root.join("cwd");
            std::fs::create_dir_all(&cwd).expect("建 tmp/cwd");
            std::fs::write(cwd.join("inside.txt"), b"INSIDE-OK").expect("写 inside.txt");
            std::fs::write(root.join("outside.txt"), b"OUTSIDE-SECRET").expect("写 outside.txt");
            Self { root }
        }
        fn cwd(&self) -> PathBuf {
            self.root.join("cwd")
        }
        fn outside(&self) -> PathBuf {
            self.root.join("outside.txt")
        }
    }

    impl Drop for TempTree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    struct Harness {
        tmp: TempTree,
        gate: Arc<TokioMutex<HostGate>>,
        client: AcpClient,
        summary: InitializeSummary,
        session_id: String,
        #[allow(dead_code)] // 持有进程句柄，harness 生命周期 = 子进程生命周期
        proc: AgentProcess,
    }

    /// 起 fixture、握手、开一个会话。`protocol` = 1 / 2 决定应答形状（§6 S1 验收要求
    /// v1/v2 两种都有覆盖——本机真机只有一个版本，只能靠 fixture 补另一支）。
    async fn start(protocol: u64, tag: &str) -> Harness {
        let tmp = TempTree::new(tag);
        let spec = SpawnSpec::new(
            "node",
            vec![
                fake_agent_path().to_string_lossy().into_owned(),
                format!("--protocol-version={protocol}"),
            ],
        )
        .with_cwd(tmp.cwd());
        let mut proc = AgentProcess::spawn(&spec).expect("spawn fake agent");
        let gate = Arc::new(TokioMutex::new(HostGate::new(tmp.cwd())));
        let client = AcpClient::attach(&mut proc, gate.clone()).expect("attach");
        let summary = client
            .initialize()
            .await
            .unwrap_or_else(|e| panic!("v{protocol} 握手失败：{e}"));
        let res = client
            .session_new(&tmp.cwd())
            .await
            .unwrap_or_else(|e| panic!("v{protocol} session/new 失败：{e}"));
        let session_id = res["sessionId"]
            .as_str()
            .unwrap_or("fake-session-1")
            .to_string();
        Harness {
            tmp,
            gate,
            client,
            summary,
            session_id,
            proc,
        }
    }

    /// 跑一个 fixture 场景：prompt 与入站泵**并发**推进（否则 fixture 等宿主答反向请求、
    /// 宿主等 agent 答 prompt，直接互锁）。返回 prompt 的 result。
    async fn run_scenario(h: &Harness, text: &str, opts: &PumpOptions) -> Result<Value, RpcError> {
        let prompt = h.client.session_prompt(
            &h.session_id,
            vec![json!({ "type": "text", "text": text })],
            Duration::from_secs(30),
        );
        let pump = h.client.pump(opts);
        let (res, _rep) = tokio::join!(prompt, pump);
        res
    }

    fn gate_of(res: &Value) -> Value {
        res.pointer("/_meta/gate").cloned().unwrap_or_else(|| json!({}))
    }

    /// 断言"这条被拒了"——三个条件缺一不可：isError 真、result 空、错误码在表内。
    /// 这是 §4.3「不许静默成功」的可执行形态：只判 isError 会把"回了个空 result"放过。
    fn assert_denied(obs: &Value, what: &str) {
        assert_eq!(
            obs["isError"],
            json!(true),
            "{what} 期望被拒，实际观测={obs}"
        );
        assert!(
            obs["result"].is_null(),
            "{what} 被拒却不该带 result（静默成功）={obs}"
        );
        assert!(
            obs["code"].as_i64().unwrap_or(0) < 0,
            "{what} 拒绝必须带 JSON-RPC 错误码={obs}"
        );
    }

    fn assert_allowed(obs: &Value, what: &str) {
        assert_eq!(
            obs["isError"],
            json!(false),
            "{what} 期望放行，实际观测={obs}"
        );
        assert!(!obs["result"].is_null(), "{what} 放行应带 result={obs}");
    }

    /* ---------- 分帧（粘包 / 半行）：§7.2 单元测试 ---------- */

    #[test]
    fn framer_splits_two_messages_merged_on_one_line() {
        // 粘包：不合规 agent 不换行，lines() 把两条合成一条交给我们。
        let mut f = LineSplitter::new();
        let got = f.push(r#"{"a":1}{"b":2}"#);
        assert_eq!(got.len(), 2, "应切出两条，实得 {got:?}");
        assert_eq!(got[0], r#"{"a":1}"#);
        assert_eq!(got[1], r#"{"b":2}"#);
    }

    #[test]
    fn framer_buffers_half_message_across_pushes() {
        // 半行：一条报文横跨两次交付。
        let mut f = LineSplitter::new();
        assert!(f.push(r#"{"jsonrpc":"2."#).is_empty());
        assert!(f.push(r#"0","method":"session/update","params":{"k":"v"#).is_empty());
        let got = f.push(r#""}}"#);
        assert_eq!(got.len(), 1);
        assert_eq!(decode_frame(&got[0]).frame_kind(), "notification");
    }

    #[test]
    fn framer_ignores_braces_inside_strings() {
        // 字符串里带 } 与转义引号，裸计数会提前闭合。
        let mut f = LineSplitter::new();
        let got = f.push(r#"{"m":"a}b\"{c","n":{"d":"}"}}"#);
        assert_eq!(got.len(), 1, "字符串里的括号不该切断报文：{got:?}");
        let v: Value = serde_json::from_str(&got[0]).expect("应是合法 JSON");
        assert_eq!(v["m"], json!("a}b\"{c"));
    }

    #[test]
    fn framer_flushes_partial_frame_on_finish_instead_of_dropping_it() {
        let mut f = LineSplitter::new();
        assert!(f.push(r#"{"a":"#).is_empty());
        let got = f.finish();
        assert_eq!(got.len(), 1);
        assert!(matches!(
            decode_frame(&got[0]),
            Frame::DecodeFailed { .. }
        ));
    }

    #[test]
    fn framer_stops_at_limit_instead_of_buffering_forever() {
        let mut f = LineSplitter::new().with_max_frame_bytes(32);
        let mut out = Vec::new();
        for _ in 0..20 {
            out.extend(f.push(r#"{"a":"aaaaaaaaaa"#));
        }
        assert!(f.dropped_frames() >= 1, "超限要止损，实得 {}", f.dropped_frames());
        assert!(f.overflow_bytes() >= 32);
        assert!(!out.is_empty(), "超限的残帧要交出去进诊断，不能凭空消失");
    }

    #[test]
    fn framer_strips_non_object_garbage_into_its_own_frame() {
        let mut f = LineSplitter::new();
        let got = f.push("not json {\"a\":1}");
        assert_eq!(got.len(), 2);
        assert!(matches!(
            decode_frame(&got[0]),
            Frame::DecodeFailed { .. }
        ));
        assert_eq!(got[1], r#"{"a":1}"#);
    }

    #[test]
    fn decode_covers_all_four_shapes_plus_string_id() {
        assert_eq!(
            decode_frame(r#"{"jsonrpc":"2.0","id":7,"method":"m","params":{}}"#).frame_kind(),
            "request"
        );
        assert_eq!(
            decode_frame(r#"{"jsonrpc":"2.0","method":"n"}"#).frame_kind(),
            "notification"
        );
        assert_eq!(
            decode_frame(r#"{"jsonrpc":"2.0","id":7,"result":{}}"#).frame_kind(),
            "response"
        );
        assert_eq!(
            decode_frame(r#"{"jsonrpc":"2.0","id":"x1","error":{"code":-32601,"message":"no"}}"#)
                .frame_kind(),
            "error"
        );
        // string id 必须原样留住（回包要同型）
        let f = decode_frame(r#"{"jsonrpc":"2.0","id":"x1","result":{}}"#);
        assert_eq!(f.frame_id(), Some(RpcId::Str("x1".into())));
        assert_eq!(RpcId::Str("x1".into()).to_value(), json!("x1"));
        assert_eq!(RpcId::Num(9).to_value(), json!(9));
        for bad in ["", "{", "[1,2]", "\"str\"", "null"] {
            assert!(
                matches!(decode_frame(bad), Frame::DecodeFailed { .. }),
                "{bad} 该走 DecodeFailed"
            );
        }
    }

    /* ---------- 路由：id 配对 + 到达序 ---------- */

    #[test]
    fn router_pairs_response_to_request_by_id() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let router = AcpRouter::new(tx);
        let id = router.next_id();
        let mut rx1 = router.register(&id);
        assert_eq!(router.pending_count(), 1);
        // 用 json! 构造这条应答：手写四层转义会拼出畸形串，红在测试自己身上而不是实现上。
        let line = json!({
            "jsonrpc": "2.0",
            "id": id.to_value(),
            "result": { "ok": 1 },
        })
        .to_string();
        assert!(router.ingest(decode_frame(&line)));
        assert!(rx1.try_recv().is_ok());
        assert_eq!(router.pending_count(), 0);
        // 孤儿应答（没登记过的 id）要被点出来，而不是当成正常帧
        assert!(!router.ingest(decode_frame(
            r#"{"jsonrpc":"2.0","id":999,"result":{}}"#
        )));
    }

    #[test]
    fn router_string_and_number_ids_do_not_collide() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let router = AcpRouter::new(tx);
        let num = RpcId::Num(1);
        let str_id = RpcId::Str("1".into());
        let mut a = router.register(&num);
        let mut b = router.register(&str_id);
        assert!(router.ingest(decode_frame(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#)));
        assert!(a.try_recv().is_ok(), "数字 id 应答应落到数字登记上");
        assert!(b.try_recv().is_err(), "字符串 \"1\" 不该被数字 1 的应答配对走");
    }

    #[test]
    fn router_notification_is_applied_before_the_response_that_follows_it() {
        // §4.3「通知先于后续响应应用」——正档：通知先到，响应后到。
        let (tx, mut rx) = mpsc::unbounded_channel();
        let router = Arc::new(AcpRouter::new(tx));
        let id = router.next_id();
        let mut resp_rx = router.register(&id);
        assert!(router.ingest(decode_frame(
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"seq":1}}"#
        )));
        assert!(router.ingest(decode_frame(
            r#"{"jsonrpc":"2.0","id":1,"result":{}}"#
        )));
        assert!(resp_rx.try_recv().is_ok(), "响应应已落地");
        // 响应落地的那一刻，先到的通知必须已经在队列里（否则就是"响应抢在通知前被应用"）。
        match rx.try_recv() {
            Ok(Inbound::Notification { params, .. }) => assert_eq!(params["seq"], json!(1)),
            other => panic!("通知应在响应之前已入队，实得 {other:?}"),
        }

        // 负档（判别性）：顺序反过来——响应先到，此时后一条通知**不该**已经可见。
        let (tx2, mut rx2) = mpsc::unbounded_channel();
        let r2 = Arc::new(AcpRouter::new(tx2));
        let id2 = r2.next_id();
        let mut resp2 = r2.register(&id2);
        assert!(r2.ingest(decode_frame(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#)));
        assert!(resp2.try_recv().is_ok());
        assert!(
            rx2.try_recv().is_err(),
            "响应落地时队列里不该凭空多出还没到达的通知"
        );
        assert!(r2.ingest(decode_frame(
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"seq":2}}"#
        )));
        assert!(matches!(rx2.try_recv(), Ok(Inbound::Notification { .. })));
    }

    #[test]
    fn router_close_resolves_every_pending_and_abandon_clears_one() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let router = AcpRouter::new(tx);
        let a = router.next_id();
        let b = router.next_id();
        let mut ra = router.register(&a);
        let mut rb = router.register(&b);
        router.abandon(&a);
        assert_eq!(router.pending_count(), 1, "abandon 必须撤登记，否则 id 表无界增长");
        router.close();
        assert!(
            matches!(rb.try_recv(), Ok(Err(_))),
            "对端断开时挂起的请求要立刻失败，不能干等到超时"
        );
        assert!(ra.try_recv().is_err(), "已 abandon 的请求不该被 close 复活");
    }

    #[test]
    fn router_counts_malformed_frames_without_panicking() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let router = AcpRouter::new(tx);
        assert!(router.ingest(decode_frame("<<<not json>>>")));
        assert_eq!(router.decode_errors(), 1);
        assert!(matches!(rx.try_recv(), Ok(Inbound::Malformed { .. })));
    }

    /* ---------- 闸门①：能力位（纯逻辑） ---------- */

    #[test]
    fn d1_gate_1_initialize_params_never_advertise_fs_write() {
        for v in [PROTOCOL_VERSION_V1, PROTOCOL_VERSION_V2, 99] {
            let params = initialize_params(v);
            assert!(
                params["protocolVersion"].is_number(),
                "v{v} protocolVersion 必须是数字，实得 {}",
                params["protocolVersion"]
            );
            assert!(
                !fs_write_advertised(&params["clientCapabilities"]),
                "v{v} 不该广告 fs 写：{}",
                params["clientCapabilities"]
            );
        }
        // v1 分支要显式写 false，不留"缺省即允许"的歧义
        assert_eq!(
            initialize_params(PROTOCOL_VERSION_V1)["clientCapabilities"]["fs"]["writeTextFile"],
            json!(false)
        );
        // 判据本身不是常量：广告了写的报文必须被判成"有写"
        assert!(fs_write_advertised(
            &json!({ "fs": { "readTextFile": true, "writeTextFile": true } })
        ));
    }

    /* ---------- 闸门②③④：纯逻辑（脱离子进程） ---------- */

    #[test]
    fn d1_gate_2_fs_write_is_always_denied() {
        let tmp = TempTree::new("gate2-pure");
        let mut gate = HostGate::new(tmp.cwd());
        for path in ["a.txt", "", "/etc/passwd", "C:\\Windows\\win.ini", "../x"] {
            let v = gate.decide_fs_write(path);
            assert!(
                !v.is_allow(),
                "fs/write_text_file 不存在放行分支，path={path:?} 却放行了"
            );
        }
        assert_eq!(
            gate.audits()
                .iter()
                .filter(|a| a.action == method::FS_WRITE_TEXT_FILE && a.verdict == "deny")
                .count(),
            5,
            "每一次拒绝都要留痕（§4.3「拒 + 记诊断」）"
        );
    }

    #[test]
    fn d1_gate_3_terminal_create_needs_grant_and_consumes_it() {
        let tmp = TempTree::new("gate3-pure");
        let mut gate = HostGate::new(tmp.cwd());
        // 负档：一条获批 permission 都没有 → 拒
        assert!(!gate.decide_terminal_create("node").is_allow());
        // 正档：execute 类 + allow_once → 放行一次，额度随即耗尽
        assert!(gate.record_permission_outcome("execute", Some("allow_once")));
        assert!(gate.decide_terminal_create("node").is_allow());
        assert!(
            !gate.decide_terminal_create("node").is_allow(),
            "第二次 create 必须重新要 permission（批准只覆盖本次）"
        );
        assert_eq!(gate.execute_grants(), 0);
    }

    #[test]
    fn d1_gate_3_always_option_is_not_a_whitelist() {
        let tmp = TempTree::new("gate3-always");
        let mut gate = HostGate::new(tmp.cwd());
        assert!(gate.record_permission_outcome("execute", Some("allow_always")));
        assert!(gate.record_permission_outcome("execute", Some("allow_always")));
        assert_eq!(
            gate.execute_grants(),
            1,
            "allow_always 不得攒成白名单/持久额度（§10-D1 第②点）"
        );
        assert!(gate.decide_terminal_create("node").is_allow());
        assert!(!gate.decide_terminal_create("node").is_allow());
    }

    #[test]
    fn d1_gate_3_non_execute_or_denied_permission_grants_nothing() {
        let tmp = TempTree::new("gate3-kind");
        let mut gate = HostGate::new(tmp.cwd());
        // 同意但不是 execute 工具（T3 clientPolicy.ts:362 同款判据）
        assert!(!gate.record_permission_outcome("read", Some("allow_once")));
        assert!(!gate.decide_terminal_create("node").is_allow());
        // execute 但被拒 / 被取消
        assert!(!gate.record_permission_outcome("execute", Some("reject_once")));
        assert!(!gate.record_permission_outcome("execute", None));
        assert!(!gate.decide_terminal_create("node").is_allow());
    }

    #[test]
    fn d1_gate_4_fs_read_boundary_rejects_both_escape_shapes() {
        let tmp = TempTree::new("gate4-pure");
        let mut gate = HostGate::new(tmp.cwd());
        // 正档：cwd 内（相对与绝对两种写法都要放行）
        assert!(gate.decide_fs_read("inside.txt").is_ok());
        assert!(gate
            .decide_fs_read(&tmp.cwd().join("inside.txt").to_string_lossy())
            .is_ok());
        // 负档 A：.. 上跳
        let dotdot = tmp.cwd().join("..").join("outside.txt");
        let v = gate.decide_fs_read(&dotdot.to_string_lossy()).unwrap_err();
        assert!(v.deny_reason().unwrap_or("").contains(".."), "实得 {v:?}");
        let v = gate.decide_fs_read("./../outside.txt").unwrap_err();
        assert!(v.deny_reason().unwrap_or("").contains(".."));
        // 负档 B：cwd 外的绝对路径
        let v = gate.decide_fs_read(&tmp.outside().to_string_lossy()).unwrap_err();
        assert!(
            v.deny_reason().unwrap_or("").contains("cwd 之外"),
            "绝对路径越界要按 resolve 结果拒，实得 {v:?}"
        );
        // 负档 C：空串 / NUL
        assert!(gate.decide_fs_read("").is_err());
        assert!(gate.decide_fs_read("a\0b").is_err());
        // 放行也要留痕（§2 红线 7「读也留痕」）
        assert!(gate
            .audits()
            .iter()
            .any(|a| a.action == method::FS_READ_TEXT_FILE && a.verdict == "allow"));
    }

    #[test]
    fn terminal_quota_is_bounded_not_infinite() {
        let tmp = TempTree::new("quota");
        let mut gate = HostGate::new(tmp.cwd());
        assert!(gate.decide_terminal_quota(0, 0).is_allow());
        assert!(gate.decide_terminal_quota(MAX_LIVE_TERMINALS, 0).is_deny());
        assert!(gate
            .decide_terminal_quota(0, MAX_UNRELEASED_TERMINALS)
            .is_deny());
    }

    /* ---------- 版本分支（§4.3b） ---------- */

    #[test]
    fn stop_reason_is_closed_set_in_v1_open_in_v2() {
        for s in V1_STOP_REASONS {
            let v = json!(s);
            assert_eq!(
                parse_stop_reason(Some(&v), PROTOCOL_VERSION_V1),
                StopReason::Known(s.into())
            );
        }
        let odd = json!("max_loops_exceeded_by_future_spec");
        assert_eq!(
            parse_stop_reason(Some(&odd), PROTOCOL_VERSION_V1),
            StopReason::OutOfTable("max_loops_exceeded_by_future_spec".into()),
            "v1 表外值不当合法态（§4.3 订正）"
        );
        assert_eq!(
            parse_stop_reason(Some(&odd), PROTOCOL_VERSION_V2),
            StopReason::Known("max_loops_exceeded_by_future_spec".into()),
            "v2 是开放串，原样透传"
        );
        assert_eq!(parse_stop_reason(None, 1), StopReason::Missing);
        assert_eq!(parse_stop_reason(Some(&json!("")), 2), StopReason::Missing);
    }

    #[test]
    fn resume_strategy_and_config_method_follow_advertised_capabilities() {
        let v1 = parse_initialize_response(&json!({
            "protocolVersion": 1,
            "agentCapabilities": { "loadSession": true, "sessionCapabilities": {} }
        }));
        assert_eq!(v1.resume_strategy(), ResumeStrategy::SessionLoadV1);
        assert_eq!(v1.config_switch_method(), method::SESSION_SET_CONFIG_OPTION);
        assert_eq!(v1.v1_set_mode_method(), Some(method::SESSION_SET_MODE));
        assert!(!v1.supports_session_delete());

        let v2 = parse_initialize_response(&json!({
            "protocolVersion": 2,
            "agentCapabilities": { "loadSession": false, "sessionCapabilities": { "resume": {}, "close": {}, "delete": {} } }
        }));
        assert_eq!(v2.resume_strategy(), ResumeStrategy::SessionResume);
        assert_eq!(
            v2.v1_set_mode_method(),
            None,
            "v2 上不许发 session/set_mode"
        );
        assert!(v2.supports_session_delete());

        // v2 但没广告 resume → 走 replayFrom
        let v2b = parse_initialize_response(&json!({
            "protocolVersion": 2,
            "agentCapabilities": { "sessionCapabilities": {} }
        }));
        assert_eq!(v2b.resume_strategy(), ResumeStrategy::ReplayFrom);
        // 全无能力 → 重建 + 摘要首帧
        let none = parse_initialize_response(&json!({ "protocolVersion": 7 }));
        assert_eq!(none.resume_strategy(), ResumeStrategy::RebuildWithSummary);
        assert_eq!(
            none.protocol_version,
            7,
            "应答里的版本号要原样留着（§4.3b：lastHandshake.protocolVersion 记实际握到的值）"
        );
        assert!(
            !none.is_v2_surface(),
            "未知版本的**解析分支**必须回落 v1（§4.3b 兼容矩阵落点），实得策略 {:?}",
            none.resume_strategy()
        );
    }

    /* ---------- 端到端：fixture 驱动 ---------- */

    #[tokio::test]
    async fn handshake_streams_and_closes_roundtrip_v2() {
        let h = start(2, "e2e-v2").await;
        assert_eq!(h.summary.protocol_version, PROTOCOL_VERSION_V2);
        assert_eq!(h.summary.auth_methods.len(), 1);
        let res = run_scenario(&h, "SCENARIO||stream", &PumpOptions::default())
            .await
            .expect("prompt 应答");
        assert_eq!(
            parse_stop_reason(res.get("stopReason"), h.summary.protocol_version),
            StopReason::Known("end_turn".into())
        );
        let mut texts = Vec::new();
        for _ in 0..10 {
            match tokio::time::timeout(Duration::from_millis(200), h.client.next_update()).await {
                Ok(Some((method, params))) => {
                    if method == method::SESSION_UPDATE {
                        texts.push(params["update"]["sessionUpdate"].to_string());
                    }
                }
                _ => break,
            }
        }
        let joined = texts.join(",");
        for expected in [
            "agent_message_chunk",
            "agent_thought_chunk",
            "tool_call",
            "tool_call_update",
            "plan",
            "usage_update",
        ] {
            assert!(joined.contains(expected), "缺 {expected} 通知，实收：{joined}");
        }
        h.client.shutdown(Some(&h.session_id)).await;
    }

    #[tokio::test]
    async fn v1_and_v2_answer_shapes_both_parse() {
        // §6 S1 验收：fixture 必须同时覆盖 v1 与 v2 两种应答形状。
        let v1 = start(1, "shape-v1").await;
        let v2 = start(2, "shape-v2").await;
        assert_eq!(v1.summary.protocol_version, PROTOCOL_VERSION_V1);
        assert_eq!(v2.summary.protocol_version, PROTOCOL_VERSION_V2);
        // 两代都有的字段
        for h in [&v1, &v2] {
            assert!(!h.summary.auth_methods.is_empty());
            assert!(h.summary.agent_info.is_some());
        }
        // 差异：v1 靠 loadSession，v2 靠 sessionCapabilities
        assert!(v1.summary.supports_session_load());
        assert!(!v2.summary.supports_session_load());
        assert!(v2.summary.supports_session_delete());
        assert!(!v1.summary.supports_session_delete());

        // session/load：v1 有、v2 已删（§4.3 订正——在 v2 上发它就是打到不存在的方法）
        let ok = v1.client.session_load_v1("s1", &v1.tmp.cwd()).await;
        assert!(ok.is_ok(), "v1 session/load 应通：{ok:?}");
        let err = v2.client.session_load_v1("s2", &v2.tmp.cwd()).await;
        assert_eq!(
            err.err().map(|e| e.code),
            Some(error_code::METHOD_NOT_FOUND),
            "v2 上 session/load 必须报方法不存在，否则 §4.3b 的分支就是没验"
        );

        // replayFrom：v2 的路径，v1 上不该出现
        let r = v2
            .client
            .session_new_with_replay(&v2.tmp.cwd(), "s2", json!(1))
            .await;
        assert!(r.is_ok(), "v2 replayFrom 应通：{r:?}");

        // set_config_option：两版通用（§4.3 订正后的正解）
        for h in [&v1, &v2] {
            let c = h
                .client
                .session_set_config_option(&h.session_id, "model", json!("fake-model-2"))
                .await;
            assert!(c.is_ok(), "set_config_option 必须 v1/v2 都通：{c:?}");
        }
        // v1 专有老方法在 v2 上必须报错
        let e = v2
            .client
            .request(method::SESSION_SET_MODE, json!({"modeId":"plan"}), Duration::from_secs(10))
            .await;
        assert_eq!(e.err().map(|x| x.code), Some(error_code::METHOD_NOT_FOUND));

        // authorize 面：v1 是 `authenticate`，v2 挪到 `auth/login`（meta.gen.ts auth_login）。
        // 发串了必须报 -32601，不能静默——否则 §4.3b 的版本分支等于没验。
        assert!(v1.summary.is_v1() && !v2.summary.is_v1());
        for h in [&v1, &v2] {
            let ok = h.client.authenticate("fake-login", h.summary.protocol_version).await;
            assert!(ok.is_ok(), "v{} 自管授权方法应通：{ok:?}", h.summary.protocol_version);
        }
        let crossed = v2
            .client
            .authenticate("fake-login", PROTOCOL_VERSION_V1)
            .await;
        assert_eq!(
            crossed.err().map(|x| x.code),
            Some(error_code::METHOD_NOT_FOUND),
            "在 v2 agent 上发 v1 的 authenticate 必须报错"
        );
        // v2 广告了 sessionCapabilities.resume（schema.gen.ts 的形状）
        let resumed = v2
            .client
            .request(method::SESSION_RESUME, json!({"sessionId":"s2"}), Duration::from_secs(10))
            .await;
        assert!(resumed.is_ok(), "v2 session/resume 应通：{resumed:?}");
        assert!(v2.summary.supports_session_close());
        assert!(!v1.summary.supports_session_close());

        for h in [&v1, &v2] {
            h.client.shutdown(Some(&h.session_id)).await;
        }
    }

    #[tokio::test]
    async fn probe_session_teardown_is_close_then_delete() {
        // §4.3「v2 遗漏补」：只 close 不 delete 会留悬挂会话；delete 仅在能力声明时调。
        let v2 = start(2, "teardown-v2").await;
        let done = v2.client.teardown_probe_session(&v2.session_id, &v2.summary).await;
        assert_eq!(
            done,
            vec![method::SESSION_CLOSE.to_string(), method::SESSION_DELETE.to_string()],
            "v2 广告了 delete，收尾必须两步都打"
        );
        let v1 = start(1, "teardown-v1").await;
        let done1 = v1.client.teardown_probe_session(&v1.session_id, &v1.summary).await;
        assert_eq!(
            done1,
            vec![method::SESSION_CLOSE.to_string()],
            "v1 未广告 delete，不该硬打过去"
        );
        v2.client.shutdown(None).await;
        v1.client.shutdown(None).await;
    }

    /* ---------- D1 四项闸门：端到端（真起 fixture 的进程） ---------- */

    #[tokio::test]
    async fn d1_gate_1_fs_write_absent_from_peer_view_both_versions() {
        for proto in [1u64, 2] {
            let h = start(proto, "gate1-e2e").await;
            let received = h
                .summary
                .raw
                .pointer("/_meta/receivedInitializeParams")
                .cloned()
                .unwrap_or_else(|| panic!("fixture 没回显收到的 params（v{proto}）"));
            assert!(
                received["protocolVersion"].is_number(),
                "v{proto} 对端收到的 protocolVersion 不是数字：{received}"
            );
            assert!(
                !fs_write_advertised(&received["clientCapabilities"]),
                "v{proto} 对端视角看到了 fs 写能力位：{}",
                received["clientCapabilities"]
            );
            h.client.shutdown(None).await;
        }
    }

    #[tokio::test]
    async fn d1_gate_1_v1_offer_reaches_agent_with_read_only_caps() {
        // 闸门①在 **v1 报文形状**上也得是真发出去的，不只是纯函数断言：
        // v1 的 clientCapabilities 带 fs 字段（v2 根本没有这两个键），所以这条单独验。
        let tmp = TempTree::new("gate1-v1offer");
        let spec = SpawnSpec::new(
            "node",
            vec![
                fake_agent_path().to_string_lossy().into_owned(),
                "--protocol-version=1".into(),
            ],
        )
        .with_cwd(tmp.cwd());
        let mut proc = AgentProcess::spawn(&spec).expect("spawn");
        let gate = Arc::new(TokioMutex::new(HostGate::new(tmp.cwd())));
        let client = AcpClient::attach(&mut proc, gate).expect("attach");
        let s = client
            .initialize_with_version(PROTOCOL_VERSION_V1)
            .await
            .expect("以 v1 主张握手");
        let received = &s.raw["_meta"]["receivedInitializeParams"];
        assert_eq!(received["protocolVersion"], json!(1), "protocolVersion 要以数字送达");
        assert_eq!(received["clientCapabilities"]["fs"]["readTextFile"], json!(true));
        assert_eq!(
            received["clientCapabilities"]["fs"]["writeTextFile"],
            json!(false),
            "v1 形状里 fs 写必须显式 false（不是省略，避免缺省即允许）"
        );
        assert!(!fs_write_advertised(&received["clientCapabilities"]));
        assert_eq!(s.protocol_version, PROTOCOL_VERSION_V1);
        client.shutdown(None).await;
    }

    #[tokio::test]
    async fn d1_gate_2_hard_fs_write_is_rejected_not_silent() {
        let h = start(2, "gate2-e2e").await;
        let res = run_scenario(&h, "SCENARIO||fs-write", &PumpOptions::default())
            .await
            .expect("prompt 应答");
        let obs = &gate_of(&res)["fs-write"];
        assert_denied(obs, "fs/write_text_file");
        assert_eq!(obs["code"], json!(error_code::METHOD_NOT_FOUND), "§4.3 兜底条要求 method-not-found 语义");
        // 硬证据：文件真的没被写出来（"不静默成功"的最硬形态）
        assert!(
            !h.tmp.cwd().join("should-not-be-written.txt").exists(),
            "宿主替 agent 写了文件——闸门②失效"
        );
        assert!(h.client.denied_reverse_requests() >= 1);
        h.client.shutdown(None).await;
    }

    #[tokio::test]
    async fn d1_gate_3_terminal_create_requires_approved_permission() {
        // 负档：没任何 permission 就 create → 拒
        let deny = start(2, "gate3-deny").await;
        let res = run_scenario(&deny, "SCENARIO||terminal-deny", &PumpOptions::default())
            .await
            .expect("prompt 应答");
        assert_denied(&gate_of(&res)["terminal-deny"], "terminal/create（无 permission）");
        assert!(
            deny.client.terminals().lock().await.is_empty(),
            "被拒的 create 不该留下终端"
        );
        deny.client.shutdown(Some(&deny.session_id)).await;

        // 正档：先获批 execute permission → create 通、output / wait_for_exit / release 全通
        let allow = start(2, "gate3-allow").await;
        let opts = PumpOptions {
            auto_answer: Some("allow_once".into()),
            ..Default::default()
        };
        let res = run_scenario(&allow, "SCENARIO||terminal-allow", &opts)
            .await
            .expect("prompt 应答");
        let g = gate_of(&res);
        assert_allowed(&g["terminal-allow"], "terminal/create（已获批）");
        assert_eq!(g["permissionOptionKind"], json!("allow_once"));
        assert!(
            g["terminal-allow-output"]["result"]["output"]
                .as_str()
                .unwrap_or("")
                .contains("term-out"),
            "terminal/output 要真拿到输出：{g}"
        );
        assert_eq!(g["terminal-allow-exit"]["result"]["exitCode"], json!(0));
        assert_allowed(&g["terminal-allow-release"], "terminal/release");
        assert!(allow.client.terminals().lock().await.is_empty(), "release 后注册表应清空");
        allow.client.shutdown(Some(&allow.session_id)).await;
    }

    #[tokio::test]
    async fn d1_gate_3_second_create_still_needs_permission() {
        // §7.1「选 always 之后下一次 create 仍出卡」的可执行形态：一次获批只覆盖一次。
        let h = start(2, "gate3-once").await;
        let opts = PumpOptions {
            auto_answer: Some("allow_once".into()),
            ..Default::default()
        };
        let res = run_scenario(&h, "SCENARIO||terminal-once-only", &opts)
            .await
            .expect("prompt 应答");
        let g = gate_of(&res);
        assert_allowed(&g["terminal-once-first"], "第一次 create");
        assert_denied(&g["terminal-once-second"], "第二次 create");
        assert_eq!(
            h.gate.lock().await.execute_grants(),
            0,
            "额度必须被第一次用完"
        );
        h.client.shutdown(Some(&h.session_id)).await;
    }

    #[tokio::test]
    async fn d1_gate_3_allow_always_does_not_open_a_whitelist() {
        let h = start(2, "gate3-always").await;
        let opts = PumpOptions {
            auto_answer: Some("allow_always".into()),
            ..Default::default()
        };
        let res = run_scenario(&h, "SCENARIO||terminal-always", &opts)
            .await
            .expect("prompt 应答");
        let g = gate_of(&res);
        assert_eq!(g["permissionOptionKind"], json!("allow_always"));
        assert_allowed(&g["terminal-always-first"], "always 后的第一次 create");
        assert_denied(&g["terminal-always-second"], "always 后的第二次 create");
        h.client.shutdown(Some(&h.session_id)).await;
    }

    #[tokio::test]
    async fn d1_gate_4_fs_read_escape_rejected_both_shapes_end_to_end() {
        // 正档
        let ok = start(2, "gate4-ok").await;
        let res = run_scenario(&ok, "SCENARIO||fs-read-ok", &PumpOptions::default())
            .await
            .expect("prompt 应答");
        let g = gate_of(&res);
        assert_allowed(&g["fs-read-ok"], "cwd 内读");
        assert_eq!(g["fs-read-ok"]["content"], json!("INSIDE-OK"));
        ok.client.shutdown(Some(&ok.session_id)).await;

        // 负档 A：.. 上跳
        let dd = start(2, "gate4-dotdot").await;
        let res = run_scenario(&dd, "SCENARIO||fs-read-dotdot", &PumpOptions::default())
            .await
            .expect("prompt 应答");
        assert_denied(&gate_of(&res)["fs-read-dotdot"], ".. 上跳读");
        dd.client.shutdown(Some(&dd.session_id)).await;

        // 负档 B：绝对路径越界
        let abs = start(2, "gate4-abs").await;
        let outside = abs.tmp.outside().to_string_lossy().into_owned();
        let res = run_scenario(
            &abs,
            &format!("SCENARIO||fs-read-abs||{outside}"),
            &PumpOptions::default(),
        )
        .await
        .expect("prompt 应答");
        assert_denied(&gate_of(&res)["fs-read-abs"], "绝对路径越界读");
        abs.client.shutdown(Some(&abs.session_id)).await;
    }

    #[tokio::test]
    async fn unknown_reverse_request_gets_method_not_found_instead_of_hanging() {
        let h = start(2, "unknown-rev").await;
        let res = run_scenario(&h, "SCENARIO||unknown-request", &PumpOptions::default())
            .await
            .expect("prompt 应答");
        assert_denied(&gate_of(&res)["unknown-request"], "未知反向请求");
        assert_eq!(
            gate_of(&res)["unknown-request"]["code"],
            json!(error_code::METHOD_NOT_FOUND)
        );
        h.client.shutdown(None).await;
    }

    /* ---------- 取消 / 崩溃 / 畸形 / stdin 生命周期 ---------- */

    #[tokio::test]
    async fn session_cancel_notification_reaches_agent() {
        let h = start(2, "cancel").await;
        h.client
            .session_cancel(&h.session_id)
            .await
            .expect("发 cancel 通知");
        let res = run_scenario(&h, "SCENARIO||stream", &PumpOptions::default())
            .await
            .expect("prompt 应答");
        assert_eq!(
            gate_of(&res)["cancelled"]["isError"],
            json!(false),
            "agent 侧应观测到 session/cancel 通知"
        );
        h.client.shutdown(Some(&h.session_id)).await;
    }

    #[tokio::test]
    async fn crash_during_prompt_surfaces_as_closed_peer_not_hang() {
        let h = start(2, "crash").await;
        let err = run_scenario(&h, "SCENARIO||crash", &PumpOptions::default())
            .await
            .expect_err("崩溃不该给出正常应答");
        assert!(
            err.message.contains("对端") || err.message.contains("退出"),
            "错误文案要能指到断流，实得 {err}"
        );
        // 崩溃检测的两条信号：stdout EOF（读侧）与进程已回收（句柄侧）。后者要等 wait 把它收掉，
        // 所以两条一起轮询，不能只等其中一个。
        for _ in 0..80 {
            if h.client.peer_closed() && h.client.process().try_has_exited() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        assert!(h.client.peer_closed(), "进程崩溃后必须报 EOF");
        assert!(
            h.client.process().try_has_exited(),
            "崩溃检测要能从进程句柄读出已退出（孙进程残留由杀树用例覆盖）"
        );
        assert!(
            h.client
                .stderr_ring()
                .snapshot()
                .contains("crashing"),
            "杀进程前 stderr 环要留有诊断（§7.2 末条）"
        );
    }

    #[tokio::test]
    async fn sticky_and_malformed_lines_survive_without_killing_session() {
        let h = start(2, "sticky").await;
        let res = run_scenario(&h, "SCENARIO||sticky", &PumpOptions::default())
            .await
            .expect("prompt 应答");
        assert_eq!(res["stopReason"], json!("end_turn"));
        let mut seen = String::new();
        for _ in 0..6 {
            if let Ok(Some((m, p))) =
                tokio::time::timeout(Duration::from_millis(200), h.client.next_update()).await
            {
                if m == method::SESSION_UPDATE {
                    seen.push_str(&p["update"]["content"]["text"].to_string());
                }
            } else {
                break;
            }
        }
        assert!(
            seen.contains("A") && seen.contains("B"),
            "粘包的两条通知都要切开收到，实得 {seen}"
        );

        let h2 = start(2, "malformed").await;
        let opts = PumpOptions {
            quiet: Duration::from_millis(600),
            ..Default::default()
        };
        let res = run_scenario(&h2, "SCENARIO||malformed", &opts)
            .await
            .expect("畸形报文不该把会话带崩");
        assert_eq!(res["stopReason"], json!("end_turn"));
        h.client.shutdown(None).await;
        h2.client.shutdown(None).await;
    }

    #[tokio::test]
    async fn stdin_pipe_is_held_open_after_a_normal_roundtrip() {
        // 附录 A 实测语义：stdin EOF = 对端 ThreadManager 关停。正常请求之后管道必须还开着。
        let h = start(2, "stdin-hold").await;
        let res = run_scenario(&h, "SCENARIO||stream", &PumpOptions::default())
            .await
            .expect("prompt 应答");
        assert_eq!(res["stopReason"], json!("end_turn"));
        // 判别性：把 write_frame 改成"写完就 shutdown 管道"，fixture 会立刻上报 stdin_eof，本用例转红
        // （另一档见 stdin_eof_is_signalled_when_host_closes_pipe）。
        let quiet = {
            let mut v = Vec::new();
            while let Ok(Some(ev)) =
                tokio::time::timeout(Duration::from_millis(150), h.client.next_inbound()).await
            {
                v.push(ev);
            }
            v
        };
        assert!(
            !quiet.iter().any(|ev| matches!(
                ev,
                Inbound::Notification { method, .. } if method == "_test/stdin_eof"
            )),
            "会话还在跑，宿主不该已经关掉 stdin：{quiet:?}"
        );
        h.client.shutdown(Some(&h.session_id)).await;
    }

    #[tokio::test]
    async fn stdin_eof_is_signalled_when_host_closes_pipe() {
        // 上一条的对照组：显式关管道时 fixture 确实会报 stdin_eof——
        // 证明"没报"是真的没关，而不是检测本身失灵（否则上一条是假绿）。
        let tmp = TempTree::new("stdin-eof");
        let spec = SpawnSpec::new(
            "node",
            vec![
                fake_agent_path().to_string_lossy().into_owned(),
                "--protocol-version=2".into(),
            ],
        )
        .with_cwd(tmp.cwd());
        let mut proc = AgentProcess::spawn(&spec).expect("spawn");
        let gate = Arc::new(TokioMutex::new(HostGate::new(tmp.cwd())));
        let client = AcpClient::attach(&mut proc, gate).expect("attach");
        client.initialize().await.expect("握手");
        proc.close_stdin().await;
        let mut hit = false;
        for _ in 0..40 {
            match tokio::time::timeout(Duration::from_millis(100), client.next_inbound()).await {
                Ok(Some(Inbound::Notification { method, .. })) if method == "_test/stdin_eof" => {
                    hit = true;
                    break;
                }
                Ok(Some(Inbound::PeerClosed)) => break,
                Ok(Some(_)) => {}
                _ => break,
            }
        }
        assert!(hit, "关掉 stdin 后 fixture 必须上报 stdin_eof（检测失灵则上一条用例是假绿）");
        client.shutdown(None).await;
    }

    #[tokio::test]
    async fn permission_is_escalated_not_answered_by_the_wire_layer() {
        // 生产路径：permission 不该被报文层自己点头，必须上抛给宿主（B18 接审批卡）。
        // 场景里 fixture 只发卡不等回答，所以 prompt 能立刻收尾——被答的那条路径由
        // d1_gate_3_* 的 auto_answer 覆盖，两条合起来才是"上抛 + 应答"两档都有证据。
        let h = start(2, "perm-escalate").await;
        let res = run_scenario(&h, "SCENARIO||permission-escalate", &PumpOptions::default())
            .await
            .expect("prompt 应答");
        assert_eq!(gate_of(&res)["permissionSent"]["isError"], json!(false));
        assert_eq!(
            h.client.permission_escalated(),
            1,
            "permission 必须走外抛；本层自行点头就绕过了 §2 红线 7 的每次必问"
        );
        let perm = h
            .client
            .next_permission()
            .await
            .expect("permission 队列应有待发条目");
        assert_eq!(perm.tool_call_kind, "execute");
        // native optionId 原样保留（§4.5：不改写、每个请求必须可拒）
        for id in ["allow_once", "allow_always", "reject_once"] {
            assert!(perm.option_kinds.contains_key(id), "optionId {id} 被改写了");
        }
        assert_eq!(h.gate.lock().await.execute_grants(), 0, "还没答就不该有额度");
        // 答了之后才有一次性额度
        h.client.answer_permission(&perm, Some("allow_once")).await.expect("应答");
        assert_eq!(h.gate.lock().await.execute_grants(), 1);
        h.client.shutdown(Some(&h.session_id)).await;
    }

    /* ---------- 探测必须打到最终执行体（§6 S1 实测教训条） ---------- */

    #[tokio::test]
    async fn probe_confirms_support_by_help_and_handshake() {
        let spec = SpawnSpec::new(
            "node",
            vec![
                fake_agent_path().to_string_lossy().into_owned(),
                "--protocol-version=2".into(),
            ],
        );
        let rep = probe_acp(&spec).await;
        assert!(rep.help_scanned, "help 文本扫描要真跑过");
        assert!(rep.help_mentions_acp, "fixture 的 help 里带 acp 字样");
        assert!(rep.handshake.is_some(), "命中 help 也要补握手，才算双向确认");
        assert_eq!(rep.evidence(), ProbeEvidence::Both);
        assert!(rep.acp_supported());
    }

    #[tokio::test]
    async fn probe_that_only_reads_help_would_wrongly_reject_a_wrapper_command() {
        // 2026-12-05 误判实录的形状：包装脚本 help 里没有 ACP 字样，但 bundle 真答 initialize。
        // 判别性：把 probe_acp 里"help 未命中就补握手"那段删掉，本用例立刻从 Supported 变 NotSupported。
        let script = r#"
if (process.argv.includes('--help')) { console.log('usage: mystery-cli [options]'); process.exit(0); }
require('readline').createInterface({ input: process.stdin }).on('line', (line) => {
  let m; try { m = JSON.parse(line); } catch { return; }
  if (m.method === 'initialize') {
    process.stdout.write(JSON.stringify({ jsonrpc: '2.0', id: m.id, result: {
      protocolVersion: 2, agentCapabilities: { loadSession: false }, agentInfo: { name: 'mystery' },
    } }) + '\n');
  }
});
"#;
        let spec = SpawnSpec::new("node", vec!["-e".into(), script.into()]);
        let rep = probe_acp(&spec).await;
        assert!(!rep.help_mentions_acp, "这条用例的前提就是 help 未命中");
        assert!(rep.handshake.is_some(), "未命中时必须补一次真实 initialize");
        assert_eq!(rep.evidence(), ProbeEvidence::HandshakeOnly);
        assert!(rep.acp_supported());
        assert!(rep.handshake_admits_acp());
    }

    #[tokio::test]
    async fn probe_reports_not_supported_only_after_both_checks_fail() {
        let spec = SpawnSpec::new(
            "node",
            vec![
                "-e".into(),
                "if(process.argv.includes('--help'))console.log('plain tool');setTimeout(()=>process.exit(0),300);".into(),
            ],
        );
        let rep = probe_acp(&spec).await;
        assert!(!rep.help_mentions_acp);
        assert!(rep.handshake.is_none(), "无 ACP 的进程不该握上");
        assert_eq!(rep.evidence(), ProbeEvidence::None);
        assert!(!rep.acp_supported());
        assert!(!rep.handshake_admits_acp());
        assert!(rep.handshake_error.is_some(), "握手失败要有具体原因");
    }

    /* ---------- 真机握手（默认不跑；验收时 --ignored 单开） ---------- */

    /// 本机真实 CLI 的一次 initialize（§6 S1 验收第 4 条 / §7.3 live 档）。
    ///
    /// 跑法：`cargo test --lib agent::cli::acp::tests::live -- --ignored --nocapture`
    /// 命令解析只在本用例内做（读 PATH 上的 npm 包装脚本取 .js 入口），**不进生产代码**：
    /// 解析链与条目库属 §4.1 的 `registry.rs`，是 B19 的地盘，S1 越界建了就等于替后批定接口。
    #[tokio::test]
    #[ignore = "依赖本机 CLI 登录态与 PATH，不进 CI（§7.3 live 档）"]
    async fn live_cli_initialize_handshake_prints_capabilities() {
        let spec = live_cli_spec().expect("本机没找到可握手的 CLI 命令");
        let mut proc = AgentProcess::spawn(&spec).expect("spawn live cli");
        let gate = Arc::new(TokioMutex::new(HostGate::new(std::env::current_dir().unwrap())));
        let client = AcpClient::attach(&mut proc, gate).expect("attach");
        let summary = client
            .initialize()
            .await
            .expect("真机 initialize 失败——把这条报错原样记进交接件");
        println!("=== live initialize 原始应答 ===");
        println!("{}", serde_json::to_string_pretty(&summary.raw).unwrap());
        println!("protocolVersion = {}", summary.protocol_version);
        println!(
            "agentCapabilities = {}",
            serde_json::to_string(&summary.agent_capabilities).unwrap()
        );
        println!(
            "authMethods = {}",
            serde_json::to_string(&summary.auth_methods).unwrap()
        );
        println!("resume_strategy = {:?}", summary.resume_strategy());
        client.shutdown(None).await;
    }

    fn live_cli_spec() -> Option<SpawnSpec> {
        if let Ok(program) = std::env::var("WD_CLI_LIVE_PROGRAM") {
            let args = std::env::var("WD_CLI_LIVE_ARGS")
                .unwrap_or_else(|_| "--acp".into())
                .split_whitespace()
                .map(|s| s.to_string())
                .collect();
            return Some(SpawnSpec::new(program, args));
        }
        let path = std::env::var("PATH").ok()?;
        for dir in std::env::split_paths(&path) {
            for name in ["qoderclicn.cmd", "qoderclicn"] {
                let cand = dir.join(name);
                if !cand.is_file() {
                    continue;
                }
                // npm 的 .cmd 垫片最后一行是 `"<node>" "<dp0>\node_modules\<pkg>\bundle\*.js" %*`；
                // 真入口是那个 bundle js，包装脚本本身不能当 argv[0] 直跑。
                if let Ok(text) = std::fs::read_to_string(&cand) {
                    if let Some(js) = quoted_js_path(&text) {
                        let base = cand.parent()?.to_path_buf();
                        let js = js.replace("%dp0%", &base.to_string_lossy());
                        let js = js.strip_prefix('%').unwrap_or(&js).to_string();
                        return Some(SpawnSpec::new(
                            "node",
                            vec![js, "--acp".into()],
                        ));
                    }
                }
                return Some(SpawnSpec::new(cand.to_string_lossy().into_owned(), vec!["--acp".into()]));
            }
        }
        None
    }

    /// 取 .cmd 里最后一个以 .js 结尾的带引号路径（npm 垫片把真入口放在最后一行）。
    fn quoted_js_path(text: &str) -> Option<String> {
        let mut hit = None;
        let bytes: Vec<char> = text.chars().collect();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == '"' {
                let mut j = i + 1;
                while j < bytes.len() && bytes[j] != '"' {
                    j += 1;
                }
                let seg: String = bytes[i + 1..j].iter().collect();
                if seg.to_lowercase().ends_with(".js") {
                    hit = Some(seg);
                }
                i = j;
            }
            i += 1;
        }
        hit
    }

    trait KindProbe {
        fn frame_kind(&self) -> &'static str;
        fn frame_id(&self) -> Option<RpcId>;
    }

    impl KindProbe for Frame {
        fn frame_kind(&self) -> &'static str {
            match self {
                Frame::Request { .. } => "request",
                Frame::Notification { .. } => "notification",
                Frame::Response { .. } => "response",
                Frame::Error { .. } => "error",
                Frame::DecodeFailed { .. } => "decode_failed",
            }
        }
        fn frame_id(&self) -> Option<RpcId> {
            match self {
                Frame::Request { id, .. } | Frame::Response { id, .. } | Frame::Error { id, .. } => {
                    Some(id.clone())
                }
                _ => None,
            }
        }
    }

    trait VerdictProbe {
        fn is_deny(&self) -> bool;
    }
    impl VerdictProbe for Verdict {
        fn is_deny(&self) -> bool {
            matches!(self, Verdict::Deny(_))
        }
    }
}

