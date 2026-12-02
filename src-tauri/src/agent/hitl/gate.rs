//! 运行模式 × 副作用档位 = 审批判定（AgentStudio 升级 M1-2）。
//!
//! 这是审批判据的**唯一收口点**。取代此前散在各处的东西：
//!  - `agent_info.auto_tool_exec_mode` 一个布尔同时管"要不要审批"和"审批什么范围"；
//!  - `plan_approval.rs` / `recovery.rs` / `policy.rs` 里互不一致的关键词词表（判的是
//!    LLM 自己写的自然语言，不是动作）；
//!  - `check_permission(_args)` 里那个被忽略的参数（等于声明与现场脱钩）。
//!
//! 判据只有一条：**副作用越没越出工作区**。
//!
//! | 模式 | Read | WorkspaceWrite | OutsideWrite | External / Unknown |
//! |---|---|---|---|---|
//! | plan_only | 执行 | 拒绝 | 拒绝 | 拒绝 |
//! | controlled | 执行 | 执行 | 问人 | 问人 |
//! | workspace_auto | 执行 | 执行 | 执行 | 问人 |
//! | full_access | 执行 | 执行 | 执行 | 执行 |
//!
//! `plan_only` 用**拒绝**而不是问人：规划模式的意义就是"这一轮只许想和看"，
//! 弹一张卡问"要不要写"等于允许它写。拒绝原因要回灌给模型，让它改去继续探查或收口计划。
//!
//! 参数级升档（删 `.git/`、写系统路径这类"档位不高但现场危险"的操作）在 M1-3 接入，
//! 届时由本模块统一产出 `Escalate` 原因，不再各处加词表。

use crate::agent::engine::tools::ToolEffect;

/// 运行模式（对应 `agent_info.run_mode`，默认 `controlled`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunMode {
    /// 只读规划
    PlanOnly,
    /// 受控执行（默认）
    Controlled,
    /// 工作区自治
    WorkspaceAuto,
    /// 完全权限
    FullAccess,
}

/// 默认档 = 受控执行。写错、读空、老库没这列，都落这一档，**不落最宽档**。
impl Default for RunMode {
    fn default() -> Self {
        RunMode::Controlled
    }
}

impl RunMode {
    /// 解析落库/前端传来的字符串。无法识别时回**默认档**而不是最宽档。
    pub fn parse(s: &str) -> Self {
        match s {
            "plan_only" => RunMode::PlanOnly,
            "workspace_auto" => RunMode::WorkspaceAuto,
            "full_access" => RunMode::FullAccess,
            _ => RunMode::Controlled,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            RunMode::PlanOnly => "plan_only",
            RunMode::Controlled => "controlled",
            RunMode::WorkspaceAuto => "workspace_auto",
            RunMode::FullAccess => "full_access",
        }
    }

    /// 人读标签（模式切换器、审批卡、运行台账都要用同一个说法）。
    pub fn label(self) -> &'static str {
        match self {
            RunMode::PlanOnly => "只读规划",
            RunMode::Controlled => "受控执行",
            RunMode::WorkspaceAuto => "工作区自治",
            RunMode::FullAccess => "完全权限",
        }
    }
}

/// 判定结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gate {
    /// 直接执行。
    Execute,
    /// 挂起问人，带原因（审批卡要能回答"为什么要问我"）。
    Ask(String),
    /// 拒绝执行，原因回灌给模型。
    Refuse(String),
}

/// 判定矩阵。`effect` 来自工具声明，`tool` 只用于把原因写成人能看懂的一句话。
pub fn decide(mode: RunMode, effect: ToolEffect, tool: &str) -> Gate {
    use ToolEffect as E;
    let name = effect.as_str();
    match (mode, effect) {
        // 完全权限：全放行。仍逐条留痕（留痕在 tool_round 执行侧，不在这里）。
        (RunMode::FullAccess, _) => Gate::Execute,
        // 只读规划：除只读外一律拒绝。
        (RunMode::PlanOnly, E::Read) => Gate::Execute,
        (RunMode::PlanOnly, _) => Gate::Refuse(format!(
            "当前是「{}」模式，只允许读取与检索；{tool} 的副作用档位是 {name}。要继续动文件，请先把计划交用户确认。",
            RunMode::PlanOnly.label()
        )),
        // 受控执行：工作区内写直接干，越界与外部要点头。
        (RunMode::Controlled, E::Read | E::WorkspaceWrite) => Gate::Execute,
        (RunMode::Controlled, E::OutsideWrite) => Gate::Ask(format!(
            "{tool} 的写落在工作区之外或不可静态证明边界（档位 {name}），默认档「{}」需要你点头",
            RunMode::Controlled.label()
        )),
        (RunMode::Controlled, E::External | E::Unknown) => Gate::Ask(format!(
            "{tool} 会离开本机或未能声明副作用档位（档位 {name}），默认档「{}」需要你点头",
            RunMode::Controlled.label()
        )),
        // 工作区自治：命令与脚本也放行；离开本机仍要点头。
        (RunMode::WorkspaceAuto, E::Read | E::WorkspaceWrite | E::OutsideWrite) => Gate::Execute,
        (RunMode::WorkspaceAuto, E::External | E::Unknown) => Gate::Ask(format!(
            "{tool} 会离开本机或未能声明副作用档位（档位 {name}）；「{}」仍要点头",
            RunMode::WorkspaceAuto.label()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ToolEffect as E;

    fn verdict(mode: RunMode, effect: E) -> &'static str {
        match decide(mode, effect, "t") {
            Gate::Execute => "execute",
            Gate::Ask(_) => "ask",
            Gate::Refuse(_) => "refuse",
        }
    }

    #[test]
    fn matrix_matches_the_published_table() {
        use Gate::*;
        // 每档 × 每个模式都点名断言，改矩阵必须在这里留下痕迹。
        assert!(matches!(decide(RunMode::PlanOnly, E::Read, "t"), Execute));
        for e in [E::WorkspaceWrite, E::OutsideWrite, E::External, E::Unknown] {
            assert!(matches!(decide(RunMode::PlanOnly, e, "t"), Refuse(_)), "plan_only 必须拒绝 {e:?}");
        }
        assert_eq!(verdict(RunMode::Controlled, E::Read), "execute");
        assert_eq!(verdict(RunMode::Controlled, E::WorkspaceWrite), "execute");
        assert_eq!(verdict(RunMode::Controlled, E::OutsideWrite), "ask");
        assert_eq!(verdict(RunMode::Controlled, E::External), "ask");
        assert_eq!(verdict(RunMode::Controlled, E::Unknown), "ask");
        assert_eq!(verdict(RunMode::WorkspaceAuto, E::OutsideWrite), "execute");
        assert_eq!(verdict(RunMode::WorkspaceAuto, E::External), "ask");
        assert_eq!(verdict(RunMode::WorkspaceAuto, E::Unknown), "ask");
        for e in [E::Read, E::WorkspaceWrite, E::OutsideWrite, E::External, E::Unknown] {
            assert_eq!(verdict(RunMode::FullAccess, e), "execute");
        }
    }

    #[test]
    fn unknown_effect_is_never_the_loosest_branch() {
        // "声明不了"必须按最严处理：默认放行是旧 MCP 恒 ReadSafe 的病根。
        for m in [RunMode::PlanOnly, RunMode::Controlled, RunMode::WorkspaceAuto] {
            assert_ne!(verdict(m, E::Unknown), "execute", "{m:?} 不该无条件放行未声明工具");
        }
    }

    #[test]
    fn ask_and_refuse_carry_a_reason_naming_the_tool() {
        match decide(RunMode::Controlled, E::External, "native__http_request") {
            Gate::Ask(r) => assert!(r.contains("native__http_request") && r.contains("external"), "{r}"),
            other => panic!("应为 Ask，实得 {other:?}"),
        }
        match decide(RunMode::PlanOnly, E::WorkspaceWrite, "native__write_file") {
            Gate::Refuse(r) => assert!(r.contains("只读规划") && r.contains("native__write_file"), "{r}"),
            other => panic!("应为 Refuse，实得 {other:?}"),
        }
    }

    #[test]
    fn unparsable_mode_falls_back_to_default_not_full_access() {
        assert_eq!(RunMode::parse("controlled"), RunMode::Controlled);
        assert_eq!(RunMode::parse("plan_only"), RunMode::PlanOnly);
        assert_eq!(RunMode::parse("workspace_auto"), RunMode::WorkspaceAuto);
        assert_eq!(RunMode::parse("full_access"), RunMode::FullAccess);
        // 脏值 / 空串 / 手改库写错：回默认档，绝不回最宽档
        for bad in ["", "FULL_ACCESS", "yolo", "full"] {
            assert_eq!(RunMode::parse(bad), RunMode::Controlled, "{bad} 被解析成非默认档");
        }
    }
}
