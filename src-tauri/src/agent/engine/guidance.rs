//! 运行中追加引导（T5-b · 方案附录 E.2 第 1/2/4 步）。
//!
//! 一句话：**在一条已经跑起来的运行上，用户还能再说一句话，这句话排队到安全点生效，
//! 绝不打断当前这一步。**
//!
//! 形状照搬小分队那套已验证的插话信箱（`squad/squad_orchestrator.rs` 的 S2 §4.11 段：
//! 注册表 + Drop 兜底 + ≤2000 字 + 单目标 ≥2s + 审计表 `queued → delivered | dropped`），
//! 归属键换成「一次运行」——单 Agent 一条运行只有一个信箱，不需要 target 维度。
//! 消费点**不是新造的**：`pipeline.rs` 工具轮边界的 `InjectHook` 排空点早就写好了
//! （注释原话「绝不撕裂工具调用」），此前单 Agent 路径硬传 `None`（见 runtime.rs），
//! 本模块把它接上。所以 T5-b 是接线，不是造机制。
//!
//! 命名说明（两名一事，别读成两套机制）：命令叫 `submit_run_guidance`（E.2 第 2 步定的名），
//! 审计表叫 `agent_run_inject`（E.2 第 4 步定的名，沿用小分队 `agent_squad_inject` 的词）。
//! 本模块的类型与函数统一用 **guidance**；只有表名与表里的状态词沿用 **inject**。
//!
//! 为什么这里**没有** `unattended` 拒绝分支（小分队有）：小分队的无人值守要挡的是
//! 「广播给一个没人在看的会话」，它有 broadcast 这条第三路入口；单 Agent 的插话只有
//! 定向入口（前端输入框 / MCP 显式调用），有人发就有人在等，拒绝反而把驱动方的正当
//! 操作拦掉。且单 Agent 路径 `run_pipeline(..., unattended=false, ...)` 恒为 false，
//! 本来就没有"无人值守"这个事实源可用。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use sqlx::Row;
use tauri::AppHandle;

use crate::agent::engine::runtime::now_ms;

/// 单条引导长度上限（字符）。与小分队 `validate_inject_input` 同口径（§4.11.8）——
/// 插话是"补一句"，不是"贴一份新方案"；超长应当开新一轮或走步骤级引导。
pub const MAX_GUIDANCE_CHARS: usize = 2000;

/// 同一条运行的两次插话最小间隔（毫秒）。同小分队口径，防刷屏把模型按在原地反复改方向。
pub const MIN_SEND_INTERVAL_MS: i64 = 2000;

/// 引导在什么时候生效（对外文案与事件里都说这一个值）。
/// 拍板依据见方案 §2.2 第 2 条 / 附录 E.4 #2：允许打断当前这一步会留下半截工具状态。
pub const EFFECTIVE_AT: &str = "next_tool_round";

/// 投递状态词汇（`agent_run_inject.status` 的唯一事实源）。
/// 与小分队那张表同词，这样"哪条插话到底送达没有"在两张表里是同一个问法。
pub mod inject_status {
    pub const QUEUED: &str = "queued";
    pub const DELIVERED: &str = "delivered";
    pub const DROPPED: &str = "dropped";
}

/// 来源词汇（`agent_run_inject.source` 的唯一事实源）。
/// 只列**真的有写方**的两条通道：前端输入框与 MCP 工具。步骤级恢复卡的接管指示
/// 不进这张表（它走工具轮内联注入，见 `tool_round.rs` 的接管分支与本文件末尾说明）。
pub mod inject_source {
    pub const UI: &str = "ui";
    pub const MCP: &str = "mcp";
}

static INJECT_SEQ: AtomicU64 = AtomicU64::new(0);

fn next_inject_id() -> String {
    format!(
        "rnij_{}_{:05}",
        now_ms(),
        INJECT_SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

/// 一条待投递的引导（内存信箱元素；`agent_run_inject` 行是审计源）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuidanceNote {
    pub id: String,
    /// `inject_source::*`
    pub source: &'static str,
    pub content: String,
}

/// 一条已绑定归属的运行信箱。
///
/// 生命周期跟着 `AgentTaskState`（状态束随 `RunningGuard` Drop 回收），并由本模块的
/// `begin` / `end` 显式绑运行与解绑：**未绑定就拒收**，这样"上一轮跑完还剩的插话"
/// 不会串进下一轮（新一轮换了上下文，旧插话指向的是已经不存在的那一步）。
#[derive(Default)]
struct MailboxState {
    run_id: Option<String>,
    agent_id: Option<String>,
    session_id: Option<String>,
    notes: VecDeque<GuidanceNote>,
    /// 已投递过的引导正文（**不清空**）：每个步骤是独立的微 ReAct 上下文，
    /// 只在当前步骤的工具轮边界注入一次的话，下一步骤根本看不见这句话
    /// （真机 2026-12-04 实测：插话落在步骤 1，步骤 2 照原计划写完 TWO）。
    /// 所以这句话除了当场生效，还要跟着后面的每一步——见 `carried_block`。
    carried: Vec<String>,
    last_send_ms: Option<i64>,
}

/// `carried` 的条数上限。超了丢最旧的：引导是"越说越收拢"的过程，
/// 早期那句已被后续步骤消化过，留着只会挤占 prompt。
pub const MAX_CARRIED_NOTES: usize = 20;

pub struct GuidanceMailbox {
    state: Mutex<MailboxState>,
}

/// 拒绝原因。`code` 是给机检与日志用的稳定串，`message` 是给人的说法——
/// 分开的理由和台账状态词一样：文案会改，判据不该跟着改。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuidanceError {
    /// 没有绑定中的运行（还没起播，或已经收尾解绑）。
    NotRunning,
    Empty,
    TooLong,
    TooFrequent(i64),
}

impl GuidanceError {
    pub fn code(&self) -> &'static str {
        match self {
            GuidanceError::NotRunning => "not_running",
            GuidanceError::Empty => "empty",
            GuidanceError::TooLong => "too_long",
            GuidanceError::TooFrequent(_) => "too_frequent",
        }
    }

    pub fn message(&self) -> String {
        match self {
            GuidanceError::NotRunning => "这条运行已经结束或还没就绪，插话无处投递".to_string(),
            GuidanceError::Empty => "引导内容不能为空".to_string(),
            GuidanceError::TooLong => format!(
                "引导过长（单条 ≤{MAX_GUIDANCE_CHARS} 字，超出请拆成两条或改走新一轮任务）"
            ),
            GuidanceError::TooFrequent(wait) => format!(
                "插话太频繁（同一条运行间隔 ≥{MIN_SEND_INTERVAL_MS} 毫秒），请 {wait}ms 后再发"
            ),
        }
    }
}

impl GuidanceMailbox {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(MailboxState::default()),
        })
    }

    /// run 起播时绑定归属。返回**上一轮残留**的未投递引导（调用方负责标 dropped）。
    ///
    /// 正常情况下这里是空的：`AgentTaskState` 随 `RunningGuard` Drop 回收，新一轮是全新状态束。
    /// 非空只在一种竞态下出现——`RunningGuard::drop` 先复位 running 再从注册表摘除，
    /// 那两步之间另一个抢锁者复用了旧状态束。留着不处理就会把旧插话投给新上下文。
    pub fn begin(
        &self,
        run_id: &str,
        agent_id: &str,
        session_id: Option<&str>,
    ) -> Vec<GuidanceNote> {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let leftover = std::mem::take(&mut s.notes).into_iter().collect::<Vec<_>>();
        s.run_id = Some(run_id.to_string());
        s.agent_id = Some(agent_id.to_string());
        s.session_id = session_id.map(|x| x.to_string());
        s.last_send_ms = None;
        // 新一轮不继承上一轮的引导：它们说的是"那一次运行"的现场，串过来就是凭空加约束。
        s.carried.clear();
        leftover
    }

    /// run 收尾时解绑并取走仍未投递的引导（此后 `claim` 一律 `NotRunning`）。
    pub fn end(&self) -> Vec<GuidanceNote> {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.run_id = None;
        s.agent_id = None;
        s.session_id = None;
        s.carried.clear();
        std::mem::take(&mut s.notes).into_iter().collect()
    }

    /// 归属三元组（审计行与事件都要用）：`(run_id, agent_id, session_id)`。
    pub fn binding(&self) -> Option<(String, String, Option<String>)> {
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let run_id = s.run_id.clone()?;
        let agent_id = s.agent_id.clone()?;
        Some((run_id, agent_id, s.session_id.clone()))
    }

    /// 校验 + 限流 + 生成 id，**但还不让消费者看见**。
    ///
    /// 分两步（claim / commit）是为了让审计行先落库：反过来做的话，写库失败时
    /// 模型已经吃到那句话、库里却没有它——"插话是否送达"就只有内存一个答案了。
    pub fn claim(&self, content: &str, source: &str, at_ms: i64) -> Result<GuidanceNote, GuidanceError> {
        let trimmed = content.trim();
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.run_id.is_none() {
            return Err(GuidanceError::NotRunning);
        }
        if trimmed.is_empty() {
            return Err(GuidanceError::Empty);
        }
        if trimmed.chars().count() > MAX_GUIDANCE_CHARS {
            return Err(GuidanceError::TooLong);
        }
        if let Some(last) = s.last_send_ms {
            let wait = MIN_SEND_INTERVAL_MS - (at_ms - last);
            if wait > 0 {
                return Err(GuidanceError::TooFrequent(wait));
            }
        }
        s.last_send_ms = Some(at_ms);
        Ok(GuidanceNote {
            id: next_inject_id(),
            source: if source == inject_source::MCP { inject_source::MCP } else { inject_source::UI },
            content: trimmed.to_string(),
        })
    }

    /// 让已 claim 的引导对消费者可见（审计行落成功后调用）。
    /// 同时进 `carried`：当场生效之外，接下来的每一步都要继续带着这句话。
    pub fn commit(&self, note: GuidanceNote) {
        let carried = note.content.clone();
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.notes.push_back(note);
        s.carried.push(carried);
        let overflow = s.carried.len().saturating_sub(MAX_CARRIED_NOTES);
        if overflow > 0 {
            s.carried.drain(0..overflow);
        }
    }

    /// 后续步骤的持续引导（渲染成一整块，无引导时 None）。
    ///
    /// 与 `drain` 的分工：`drain` 是"这句话当场说给正在跑的这一步"，
    /// 这里是"这句话从下一步起仍然算数"。两者读的是同一份内容，不另设第二份真相。
    pub fn carried_block(&self) -> Option<String> {
        let items: Vec<String> = self.state.lock().unwrap_or_else(|e| e.into_inner()).carried.clone();
        if items.is_empty() {
            return None;
        }
        let mut s = String::from(
            "【用户在本轮运行中补充的指示（对接下来的每一步都有效；优先级高于原计划中与之冲突的部分）】",
        );
        for x in items {
            s.push_str(&format!("\n- {x}"));
        }
        Some(s)
    }

    /// 安全点排空（FIFO）——`pipeline.rs` 的 `InjectHook` 每工具轮边界调一次。
    pub fn drain(&self) -> Vec<GuidanceNote> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .notes
            .drain(..)
            .collect()
    }

    pub fn pending_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .notes
            .len()
    }
}

/// 注入文案的**唯一**出处：信箱排空与工具轮内联接管都调它。
///
/// 两处文案必须说同一件事——"这是用户运行中补的话、优先级高于冲突的原指令、
/// 它在工具轮边界生效"。分成两份写就会一份改一份不改，而这句话是模型判断
/// 「要不要改方向」的依据（小分队 `format_inject_user_msg` 同一段话已经分叉过一次）。
pub fn format_guidance_user_msg(content: &str) -> String {
    format!(
        "（用户运行中补充指示：{content}\n\
         以上为用户在本次运行中插入的补充指示，优先级高于原任务指令中与之冲突的部分；\
         若与既有做法冲突，先列出待改点再继续执行。\
         本条在工具轮边界生效，未打断当时正在执行的那一步。）"
    )
}

/* ------------------------------------------------------------------ *
 * 审计落表（`agent_run_inject`，schema v50）
 *
 * 与运行台账同一口径：**观测面失败不打断运行**，外层只 warn。
 * 可测核心 `*_in` 吃 pool 返回 Result，供单测断言（沿用 `run.rs` 的形状）。
 * ------------------------------------------------------------------ */

/// 写侧核心：插话入表（queued）。
pub async fn record_inject_in(
    pool: &sqlx::SqlitePool,
    note: &GuidanceNote,
    run_id: &str,
    agent_id: &str,
    session_id: Option<&str>,
) -> Result<(), String> {
    sqlx::query(
        "INSERT INTO agent_run_inject \
         (id, run_id, agent_id, session_id, source, content, status, created_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&note.id)
    .bind(run_id)
    .bind(agent_id)
    .bind(session_id)
    .bind(note.source)
    .bind(&note.content)
    .bind(inject_status::QUEUED)
    .bind(now_ms())
    .execute(pool)
    .await
    .map(|_| ())
    .map_err(|e| format!("插话审计入表失败：{e}"))
}

/// 写侧核心：批量翻状态（delivered / dropped），返回真的被改动的行数。
///
/// `status = 'queued'` 是条件而不是省略——重复排空/重复 flush 不会把 delivered
/// 改写成 dropped（那会让"送达"这条事实被后来的收尾动作抹掉）。
pub async fn mark_injects_in(
    pool: &sqlx::SqlitePool,
    ids: &[String],
    status: &str,
) -> Result<u64, String> {
    let mut changed = 0u64;
    for id in ids {
        let res = if status == inject_status::DELIVERED {
            sqlx::query(
                "UPDATE agent_run_inject SET status=?, delivered_at=? WHERE id=? AND status=?",
            )
            .bind(status)
            .bind(now_ms())
            .bind(id)
            .bind(inject_status::QUEUED)
            .execute(pool)
            .await
        } else {
            sqlx::query("UPDATE agent_run_inject SET status=? WHERE id=? AND status=?")
                .bind(status)
                .bind(id)
                .bind(inject_status::QUEUED)
                .execute(pool)
                .await
        };
        match res {
            Ok(r) => changed += r.rows_affected(),
            Err(e) => return Err(format!("插话审计翻状态失败（id={id}）：{e}")),
        }
    }
    Ok(changed)
}

/// 读某条运行的插话清单（供 `agent_get_run_trace` 之外的定点核对与前端回显）。
/// （运行时无消费者：定点核对走 agent_get_run_trace；唯一用途是下方 cfg(test) 审计机检。
///  cargo check 看不到 test cfg 会报 dead_code，特此豁免。）
#[allow(dead_code)]
pub async fn list_injects_of_run(
    pool: &sqlx::SqlitePool,
    run_id: &str,
) -> Result<Vec<(String, String, String, i64)>, String> {
    let rows = sqlx::query(
        "SELECT id, source, status, created_at FROM agent_run_inject WHERE run_id=? ORDER BY created_at, id",
    )
    .bind(run_id)
    .fetch_all(pool)
    .await
    .map_err(|e| format!("读取插话审计失败：{e}"))?;
    Ok(rows
        .iter()
        .map(|r| {
            (
                r.try_get::<String, _>("id").unwrap_or_default(),
                r.try_get::<String, _>("source").unwrap_or_default(),
                r.try_get::<String, _>("status").unwrap_or_default(),
                r.try_get::<i64, _>("created_at").unwrap_or(0),
            )
        })
        .collect())
}

/// 落表（queued）：命令层入口。归属三元组由调用方从信箱取（同一次 `claim` 的那一份），
/// 不在这里重查注册表——否则"命令拿到的状态束"与"这里再查一次的"可能不是同一个。
pub async fn record_queued(
    app: &AppHandle,
    note: &GuidanceNote,
    run_id: &str,
    agent_id: &str,
    session_id: Option<&str>,
) -> Result<(), String> {
    let pool = crate::agent::engine::round_compactor::get_pool(app).await?;
    record_inject_in(&pool, note, run_id, agent_id, session_id).await
}

/// 投递/丢弃回写：把一批 id 翻成终态并广播事件（钩子闭包与收尾守卫调用，尽力而为）。
///
/// 事件与库写同一条链上但**互不依赖**：取池失败只 warn，事件照发——
/// 前端那条气泡的状态不能因为观测面写不进去就停在"排队中"。
pub async fn settle_injects(
    app: &AppHandle,
    ids: &[String],
    status: &str,
    run_id: &str,
    agent_id: &str,
    session_id: Option<&str>,
) {
    if ids.is_empty() {
        return;
    }
    match crate::agent::engine::round_compactor::get_pool(app).await {
        Ok(pool) => {
            if let Err(e) = mark_injects_in(&pool, ids, status).await {
                tracing::warn!("[agent] guidance: {e}（run={run_id}，投出去的话不撤回）");
            }
        }
        Err(e) => tracing::warn!("[agent] guidance: 取池失败，插话状态未回写（run={run_id}）：{e}"),
    }
    for id in ids {
        crate::agent::events::emit_run_guidance(
            app,
            &crate::agent::events::RunGuidancePayload {
                guidance_id: id.clone(),
                run_id: run_id.to_string(),
                agent_id: agent_id.to_string(),
                session_id: session_id.map(|s| s.to_string()),
                status: status.to_string(),
                source: None,
                effective_at: None,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mb() -> Arc<GuidanceMailbox> {
        GuidanceMailbox::new()
    }

    /// 判据①（判别性的）：**没绑运行就不收**。
    /// 否则"上一轮没投出去的插话"会串进下一轮——那正是"静默从错上下文续跑"的小一号版本。
    #[test]
    fn unbound_mailbox_rejects_everything() {
        let m = mb();
        assert_eq!(m.claim("换个思路", inject_source::UI, 1_000), Err(GuidanceError::NotRunning));
        let m2 = m.clone();
        m2.begin("run-1", "agt-1", Some("sess-1"));
        assert!(m.claim("换个思路", inject_source::UI, 2_000).is_ok());
        m.end();
        assert_eq!(m.claim("再来一句", inject_source::UI, 9_000), Err(GuidanceError::NotRunning));
    }

    /// 判据②：长度与空白的拦截要给出**不同**的 code（文案会变，判据不能跟着变）。
    #[test]
    fn validates_length_and_blankness_separately() {
        let m = mb();
        m.begin("run-1", "agt-1", None);
        assert_eq!(m.claim("   ", inject_source::UI, 1_000).unwrap_err().code(), "empty");
        let long = "字".repeat(MAX_GUIDANCE_CHARS + 1);
        assert_eq!(m.claim(&long, inject_source::UI, 1_000).unwrap_err().code(), "too_long");
        let ok = "字".repeat(MAX_GUIDANCE_CHARS);
        assert!(m.claim(&ok, inject_source::UI, 1_000).is_ok());
    }

    /// 判据③：限流按同一条运行算，且**被拒的那一次不占位**
    /// （否则一条被拒的插话会把下一次合法插话也顶掉，等于用户白说）。
    /// 取 12_000 才有判别性：窗口锚在"上次 accepted"（10_000）上，
    /// 若实现错在"被拒也挪锚"，锚会跑到 10_500，12_000 这次就会被误拒。
    #[test]
    fn rate_limit_is_per_run_and_rejects_do_not_consume_slot() {
        let m = mb();
        m.begin("run-1", "agt-1", None);
        assert!(m.claim("第一句", inject_source::UI, 10_000).is_ok());
        let e = m.claim("第二句", inject_source::UI, 10_500).unwrap_err();
        assert_eq!(e.code(), "too_frequent");
        assert!(
            e.message().contains("1500ms"),
            "拒绝要说出还要等多久，实到：{}",
            e.message()
        );
        assert!(m.claim("第三句", inject_source::UI, 12_000).is_ok(), "被拒的那次不该占掉窗口");
        // 换一条运行重新计时（间隔键属于运行，不属于这个 Agent 的下一轮）
        let m2 = mb();
        m2.begin("run-2", "agt-1", None);
        assert!(m2.claim("新运行的第一句", inject_source::UI, 12_000).is_ok());
    }

    /// 判据④：排空是 FIFO 且**消费即清**（同一句话不会被两个安全点各注入一次）。
    #[test]
    fn drain_is_fifo_and_consuming_clears() {
        let m = mb();
        m.begin("run-1", "agt-1", None);
        let a = m.claim("A", inject_source::UI, 10_000).unwrap();
        m.commit(a.clone());
        let b = m.claim("B", inject_source::UI, 13_000).unwrap();
        m.commit(b.clone());
        let got = m.drain();
        assert_eq!(got.iter().map(|n| n.content.as_str()).collect::<Vec<_>>(), vec!["A", "B"]);
        assert!(m.drain().is_empty(), "消费即清：第二次排空必须是空的");
        assert_eq!(m.pending_count(), 0);
    }

    /// 判据⑤：`begin` 把残留退回来而不是静默清掉——静默清掉会让审计行永远停在 queued。
    #[test]
    fn begin_returns_leftovers_instead_of_dropping_them_silently() {
        let m = mb();
        m.begin("run-1", "agt-1", None);
        let n = m.claim("没来得及投出去", inject_source::UI, 10_000).unwrap();
        m.commit(n);
        let leftover = m.begin("run-2", "agt-1", None);
        assert_eq!(leftover.len(), 1);
        assert_eq!(leftover[0].content, "没来得及投出去");
        assert_eq!(m.pending_count(), 0);
    }

    /// 判据⑥：来源只认有写方的那两个值（多列一个没人写的取值就是假词表）。
    #[test]
    fn source_vocabulary_has_no_unused_value() {
        let m = mb();
        m.begin("run-1", "agt-1", None);
        let n = m.claim("来自 MCP", inject_source::MCP, 10_000).unwrap();
        assert_eq!(n.source, "mcp");
        let n2 = m.claim("来自界面", "nonsense", 13_000).unwrap();
        assert_eq!(n2.source, "ui", "未登记的来源串归一到 ui，不落进表里的野值");
    }

    /// 判据⑦：注入文案说清"下一个工具轮边界生效"——不许让人（或模型）以为立刻打断。
    #[test]
    fn rendered_message_declares_the_safe_point_not_interruption() {
        let msg = format_guidance_user_msg("先别改配置");
        assert!(msg.contains("先别改配置"));
        assert!(msg.contains("工具轮边界生效"));
        assert!(msg.contains("未打断"));
    }

    /// 判据⑧（真机 2026-12-04 抓出来的那条）：**当场投出去之外，这句话必须跟着后续每一步**。
    /// 排空（drain）只清"等着当场投递"的队列，不许清 carried——
    /// 否则插话落在步骤 1，从步骤 2 起每一步都不认它（实测：提示词让把 two.txt 改成
    /// GUIDED-9527，落在步骤 1 的上下文里，步骤 2 照原计划写了 TWO）。
    #[test]
    fn carried_guidance_survives_the_drain_that_delivered_it() {
        let m = mb();
        m.begin("run-1", "agt-1", None);
        let n = m.claim("two.txt 内容改成 GUIDED", inject_source::UI, 10_000).unwrap();
        m.commit(n);
        assert_eq!(m.drain().len(), 1, "当场那次必须排空一条");
        let block = m.carried_block().expect("投出去的那句要还跟着后续步骤");
        assert!(block.contains("GUIDED"));
        assert!(block.contains("接下来的每一步"));
        // 换一次运行不继承上一轮的引导（那是另一个现场的话）
        m.begin("run-2", "agt-1", None);
        assert!(m.carried_block().is_none(), "新一轮不许带着上一轮的约束开工");
    }

    /// carried 有上限：它是每步都要重发的正文，不能无限长。挤掉最旧的、留下最新的。
    #[test]
    fn carried_is_capped_keeping_the_newest() {
        let m = mb();
        m.begin("run-1", "agt-1", None);
        for i in 0..(MAX_CARRIED_NOTES + 5) {
            let n = m
                .claim(&format!("第{i}句"), inject_source::UI, 10_000 + (i as i64) * 3_000)
                .unwrap();
            m.commit(n);
        }
        let block = m.carried_block().unwrap();
        assert!(block.contains(&format!("第{}", MAX_CARRIED_NOTES + 4)), "最新的必须在");
        assert!(!block.contains("第0句"), "最旧的必须被挤掉");
        assert_eq!(block.matches("\n- ").count(), MAX_CARRIED_NOTES);
    }

    /* ---------------- 表这一侧：吃真实 init.sql，抓列名漂移 ---------------- */

    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    use std::str::FromStr;

    /// 与 `run.rs` 同一手法：测试库直接建真实 DDL。
    /// 引擎写侧的表名/列名是字符串，`cargo check` 查不出来，第一次真插话才炸。
    const INIT_SQL: &str = include_str!("../../../../src/assets/sql/init.sql");

    async fn pool_with_tables() -> sqlx::SqlitePool {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(SqliteConnectOptions::from_str("sqlite::memory:").unwrap())
            .await
            .unwrap();
        let mut failures = Vec::new();
        for stmt in INIT_SQL.split(';') {
            let s = stmt.trim();
            if s.is_empty() || s.lines().all(|l| l.trim().is_empty() || l.trim_start().starts_with("--")) {
                continue;
            }
            if let Err(e) = sqlx::query(s).execute(&pool).await {
                failures.push(format!("{}｜{}", e, s.chars().take(60).collect::<String>()));
            }
        }
        assert!(failures.is_empty(), "init.sql 有语句在 SQLite 上执行失败：{failures:#?}");
        pool
    }

    #[tokio::test]
    async fn audit_row_goes_queued_then_delivered() {
        let pool = pool_with_tables().await;
        let m = mb();
        m.begin("run-audit", "agt-1", Some("sess-1"));
        let note = m.claim("改一下输出目录", inject_source::UI, 10_000).unwrap();
        record_inject_in(&pool, &note, "run-audit", "agt-1", Some("sess-1")).await.unwrap();
        let listed = list_injects_of_run(&pool, "run-audit").await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].2, inject_status::QUEUED);

        let changed = mark_injects_in(&pool, &[note.id.clone()], inject_status::DELIVERED).await.unwrap();
        assert_eq!(changed, 1);
        let after = list_injects_of_run(&pool, "run-audit").await.unwrap();
        assert_eq!(after[0].2, inject_status::DELIVERED);

        // 第二次翻状态必须是 0 行：已送达的话不许被收尾改成 dropped（那会抹掉"模型吃过这句话"的事实）
        let again = mark_injects_in(&pool, &[note.id.clone()], inject_status::DROPPED).await.unwrap();
        assert_eq!(again, 0, "queued 之外的行不许再翻");
        assert_eq!(list_injects_of_run(&pool, "run-audit").await.unwrap()[0].2, inject_status::DELIVERED);
    }

    /// 两个终态来自两种不同的现场，不是同一次排空里的前一条与后一条：
    /// **安全点赶到 = delivered，没赶到 = dropped**。所以这里先排空一次（a 投出去了），
    /// 再入队 b，然后运行到终点（b 没赶上任何安全点）。
    #[tokio::test]
    async fn dropped_is_only_for_notes_never_reaching_the_model() {
        let pool = pool_with_tables().await;
        let m = mb();
        m.begin("run-drop", "agt-1", None);
        let a = m.claim("赶上了安全点", inject_source::UI, 10_000).unwrap();
        m.commit(a.clone());
        record_inject_in(&pool, &a, "run-drop", "agt-1", None).await.unwrap();
        let drained = m.drain();
        assert_eq!(drained.len(), 1);
        mark_injects_in(&pool, &[a.id.clone()], inject_status::DELIVERED).await.unwrap();

        // 排空之后用户又补了一句，但运行紧接着就到终点——这句没赶上任何安全点
        let b = m.claim("运行先到点的那句", inject_source::MCP, 13_000).unwrap();
        m.commit(b.clone());
        record_inject_in(&pool, &b, "run-drop", "agt-1", None).await.unwrap();
        let leftovers = m.end();
        assert_eq!(leftovers.len(), 1);
        mark_injects_in(&pool, &[b.id.clone()], inject_status::DROPPED).await.unwrap();

        let rows = list_injects_of_run(&pool, "run-drop").await.unwrap();
        let by_id: std::collections::HashMap<_, _> = rows.iter().map(|r| (r.0.clone(), r.2.clone())).collect();
        assert_eq!(by_id[&a.id], inject_status::DELIVERED, "排空过的那条必须记送达");
        assert_eq!(by_id[&b.id], inject_status::DROPPED, "没排空的那条必须记未送达，不许留成 queued");
        assert_eq!(rows.len(), 2, "两条都得在表里（审计不是抽样）");
    }

    /// 机检（防复发，§8 第 3 条）：**运行中插话不得改判据**。
    /// 这条链上最容易被"顺手加个开关"绕过——将来有人往信箱注入路径里塞 `run_mode` 判定，
    /// 就等于把"用户说的话"重新变成门禁输入（T1 刚拆掉的那类耦合）。
    #[test]
    fn guidance_never_feeds_the_gate() {
        let shipped = include_str!("guidance.rs").split("#[cfg(test)]").next().unwrap_or("");
        assert!(!shipped.contains("run_mode"), "插话信箱不许读运行模式档（判据来自动作，不来自用户措辞）");
        assert!(!shipped.contains("gate::decide"), "插话不许直接调门禁判定");
        let tool_round = include_str!("tool_round.rs").split("#[cfg(test)]").next().unwrap_or("");
        for f in ["guidance", "inject"] {
            assert!(
                !tool_round.contains(&format!("run_mode = {f}")) && !tool_round.contains(&format!("run_mode = crate::agent::engine::guidance")),
                "工具轮不许用插话内容改档位"
            );
        }
    }
}
