//! 高危操作人机审批管理器（对应方案步骤 3）。
//!
//! 当运行时准备执行 `RequireApproval` 级工具时，构造一个 `ApprovalRequest` 并经
//! `events::emit_awaiting_approval` 推给前端，同时通过 `tokio::sync::oneshot` 通道挂起当前
//! 循环（异步零死锁），直到前端调用 `submit_approval_decision` 回传决策。
//!
//! `ApprovalManager` 以 `Arc<Mutex<...>>` 托管于 Tauri State，支持并发多任务（按 approval_id 区分）。

use std::collections::HashMap;
use std::sync::Arc;

use serde::Deserialize;
use tokio::sync::Mutex;
use tokio::sync::oneshot;

use crate::agent::types::ApprovalRequest;

/// 前端回传的审批决策。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalDecisionInput {
    pub approval_id: String,
    /// 决策：approve | skip | takeover。
    pub decision: String,
    /// 接管时携带的用户补充指示（takeover 时有效，空等价于 approve）。
    #[serde(default)]
    pub guidance: Option<String>,
    /// 15007 边审批策略：「本任务内记住该授权」勾选（默认 false）。
    /// 勾选时由 `submit_approval_decision` 把 `grant_key` 写入 runtime 授权集，
    /// 同信号后续操作本任务内不再询问。
    #[serde(default)]
    pub remember: bool,
    /// 策略授权 key（与 ApprovalRequest.grant_key 回传配对；remember 时必带）。
    #[serde(default)]
    pub grant_key: Option<String>,
}

/// 单个挂起的审批：发送端（运行时持有，接收决策）。
struct Pending {
    tx: oneshot::Sender<ApprovalOutcome>,
    /// 原始请求快照（供 `current_request` 向外部 Agent 暴露「正在等什么审批」）。
    request: ApprovalRequest,
}

/// 审批结果（发回运行时）。
///
/// - `Approve`：授权执行；
/// - `Skip`：**用户明确选了跳过**（不执行、不重试，按原计划继续下一步，记 skipped）；
/// - `Takeover(guidance)`：授权执行 + 注入用户补充指示引导重跑（Mixed-initiative）；
/// - `Timeout(reason)`：**没有收到任何人工决策**——等到超时（没人在线）。
/// - `Cancelled(reason)`：**审批通道被撤走**——用户点「停止」、「成员 run 已结束/被取消」、
///   窗口关闭。同属"没收到人工决策"，但和 `Timeout` 必须分开：`Timeout` 之后任务还能带降级
///   继续跑，`Cancelled` 之后整条流水线就此按 `cancelled` 收尾。
///
/// `Skip` 与 `Timeout` 分开是必须的：过去两条都收敛成 `Skip`，于是运行台账里
/// "用户看了一眼说算了" 和 "没人在线、卡到自动放行/丢弃" 长得一模一样，
/// 降级原因、复盘、以及"该不该继续烧下一轮 token"三件事都没法分别处置。
/// `Cancelled` 再拆一刀是 M1-B：清理路径（`cancel` / `clear_member_approvals`）过去也发
/// `Skip`，于是"我点了停止"和"我跳过了这一步"又共用回一个值、同一条降级原因。
/// 超时按**拒绝**处理并终止本步骤：没人应答时让模型换别的工具接着试，等于无人值守地烧钱。
#[derive(Debug, Clone)]
pub enum ApprovalOutcome {
    Approve,
    Skip,
    Takeover(String),
    Timeout(&'static str),
    Cancelled(&'static str),
}

/// 审批挂起超时兜底（单 Agent）：用户不点弹窗时任务不能永久挂死。
pub const SINGLE_AGENT_APPROVAL_TIMEOUT_SECS: u64 = 300;
/// 审批挂起超时兜底（小分队成员）：2026-10-01 复盘——此前沿用 300s 一刀切，用户
/// 打开工作台时审批常已被超时 Skip，LLM 随后原样重试同一工具 → 新 approvalId →

/// `ApprovalManager::suspend` 的返回。`needs_emit=false` 表示审批在进入任何挂起表
/// 之前已被策略短路（同工具短时记忆命中 / 无人值守低危自动批）：调用方不得再向
/// 前端广播「等待授权」事件，否则会渲染一张永远无法决议、点掉还报「已失效」的死卡。
pub struct SuspendOutcome {
    pub rx: oneshot::Receiver<ApprovalOutcome>,
    pub needs_emit: bool,
}

/// 审批管理器（托管于 Tauri State）。
#[derive(Clone, Default)]
pub struct ApprovalManager {
    pending: Arc<Mutex<HashMap<String, Pending>>>,
}

impl ApprovalManager {
    /// 审批挂起超时兜底（单 Agent）：用户不点弹窗时任务不能永久挂死。
    pub fn approval_timeout_secs(&self) -> u64 {
        SINGLE_AGENT_APPROVAL_TIMEOUT_SECS
    }

    pub fn new() -> Self {
        Self {
            pending: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// 挂起等待决策：注册 pending 并立即返回接收端，由调用方 `await`。
    /// 2026-10-01 复盘：挂起注册必须先于前端事件广播（调用方在 `needs_emit=true`
    /// 时才发事件），用户秒点批准不会命中「已失效」；策略短路（记忆/无人值守）时
    /// `needs_emit=false`，前端不弹卡。
    #[tracing::instrument(skip_all)]
    pub async fn suspend(&self, request: ApprovalRequest) -> SuspendOutcome {

        let (tx, rx) = oneshot::channel();
        let approval_id = request.approval_id.clone();
        let tool_name = request.tool_name.clone();
        self.pending
            .lock()
            .await
            .insert(approval_id.clone(), Pending { tx, request });
        tracing::info!(
            "[agent] approval: 已挂起 approval_id={} tool={} 当前pending={}个",
            approval_id,
            tool_name,
            self.pending.lock().await.len(),
        );
        SuspendOutcome { rx, needs_emit: true }
    }

    /// 前端回传决策：唤醒对应挂起的任务。无匹配 id 时返回 false（已超时/不存在）。
    pub async fn resolve(&self, decision: ApprovalDecisionInput) -> bool {
        let approval_id = decision.approval_id.clone();
        let outcome = match decision.decision.to_lowercase().as_str() {
            "approve" => ApprovalOutcome::Approve,
            "skip" => ApprovalOutcome::Skip,
            "takeover" => ApprovalOutcome::Takeover(decision.guidance.unwrap_or_default()),
            other => {
                tracing::info!("[agent] approval: 未知决策 {}，按跳过处理", other);
                ApprovalOutcome::Skip
            }
        };
        let mut pending = self.pending.lock().await;
        if let Some(p) = pending.remove(&approval_id) {
            // 通道已关闭（接收方被 drop）则忽略。
            let sent = p.tx.send(outcome).is_ok();
            tracing::info!(
                "[agent] approval: 收到决策 approval_id={} sent={} 剩余pending={}个",
                approval_id, sent, pending.len(),
            );
            sent
        } else {
            tracing::info!(
                "[agent] approval: 未找到挂起项 approval_id={}（可能已超时/取消）",
                approval_id
            );
            false
        }
    }

    /// 超时/取消时清理挂起项（避免内存泄漏）。
    pub async fn cancel(&self, approval_id: &str) {
        let removed_local = self.pending.lock().await.remove(approval_id).is_some();
        tracing::info!(
            "[agent] approval: 清理 approval_id={} local_removed={}",
            approval_id, removed_local
        );
    }

    /// 读取挂起中的原始请求（host_grant 写入需要其中的 host_meta / run_id 上下文）。
    pub async fn pending_request(&self, approval_id: &str) -> Option<ApprovalRequest> {
        self.pending.lock().await.get(approval_id).map(|p| p.request.clone())
    }

    /// 全局停止时清空所有挂起审批：drop 全部 Sender → 对应 `rx.await` 走拒绝分支，
    /// 唤醒被审批挂起的流水线（否则「停止」无法跳出 `rx.await` 挂起）。
    /// 幂等：已 `resolve` 的条目不在 Map 中，`clear` 无副作用。
    pub async fn cancel_all(&self) {
        let count = {
            let mut pending = self.pending.lock().await;
            let n = pending.len();
            pending.clear();
            n
        };
        if count > 0 {
            tracing::info!("[agent] approval: cancel_all 清空 {} 个挂起审批", count);
        }
    }

    /// 是否有审批在挂起（供 `agent_get_status` 暴露 `waiting_approval`）。
    pub async fn has_pending(&self) -> bool {
        !self.pending.lock().await.is_empty()
    }

    /// 取当前挂起的审批请求快照（同一时刻通常仅一个）。供 MCP 状态详情向外部 Agent
    /// 透出「正在等哪条高危操作审批」。无挂起时返回 None。
    pub async fn current_request(&self) -> Option<ApprovalRequest> {
        let pending = self.pending.lock().await;
        pending.values().next().map(|p| p.request.clone())
    }
}


#[cfg(test)]
mod member_approval_tests {
    use super::*;
    use crate::agent::types::ApprovalRequest;

    fn req(id: &str, tool: &str) -> ApprovalRequest {
        ApprovalRequest {
            approval_id: id.into(),
            tool_name: tool.into(),
            description: "test".into(),
            args: "{}".into(),
            kind: "other".into(),
            hint: None,
            reason: None,
            grant_key: None,
            domain: None,
            host_meta: None,
            run_id: None,
        }
    }


    /// M1-B：取消语义必须与"用户跳过本步"分家——旧实现两条清理路径（`cancel` /
    /// `clear_member_approvals`）都发 `Skip`，于是"我点了停止"和"我跳过了这一步"
    /// 在台账里共用一个值和一条降级原因。


    #[tokio::test]
    async fn single_agent_approval_keeps_short_timeout_and_emit() {
        let manager = ApprovalManager::new();
        assert_eq!(manager.approval_timeout_secs(), SINGLE_AGENT_APPROVAL_TIMEOUT_SECS);
        let suspended = manager.suspend(req("ap-single-1", "native__write_file")).await;
        assert!(suspended.needs_emit);
    }
}
