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
//! 参数级升档见本模块 `escalate()`（M1-3③ 第 1 步）：矩阵只看能力，升档看现场落在哪。
//! 两者都在这里产出原因，别处不再另立判据。

use crate::agent::engine::policy::EdgeOp;
use crate::agent::engine::tools::ToolEffect;
use serde_json::Value;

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

/// 升档结果：只带判定理由。
///
/// 这里曾有第二个字段 `grant_key`，用来查本地授权集（"批准过一次同信号就不再问"）。
/// 那套集已在 M1-3③ 第 4 步撤销——它的键是信号粒度、不含参数，等于按名字放行整类操作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Escalation {
    pub reason: String,
}

/// 参数级升档：矩阵判成放行、但**现场**落在危险位置时，把 `Execute` 改判成要点头。
///
/// 判据是"路径归一化之后落在哪"，不是"文本里有没有危险词"：
///  ① 目标越出 workspace 根；② 命中受保护路径集合（凭据 / CI 配置 / lockfile / 系统目录）。
/// 取参与信号表都复用 `engine::policy`（`edge_targets` + `RISKY_SIGNALS`），
/// 不另造第三套匹配。本函数**不看任何授权集**，也不看「步骤失败时」那一档开关：
/// 命中就是命中，问不问只由模式与位置决定。
///
/// `full_access` 恒不升档：那一档对用户的承诺是「全放行、只逐条留痕」，在这里偷偷
/// 弹卡等于说谎。要挡这类现场就去掉那一档，而不是给它加例外。
pub fn escalate(
    mode: RunMode,
    tool: &str,
    edge: Option<EdgeOp>,
    args: &Value,
    workspace: Option<&str>,
) -> Option<Escalation> {
    if mode == RunMode::FullAccess {
        return None;
    }
    let edge = edge?;
    let targets = crate::agent::engine::policy::edge_targets(edge, args);
    let hit = crate::agent::engine::policy::evaluate_edge(edge, &targets, workspace)?;
    // T1⑤：越界与"命中某条系统目录特征"是两件事，卡片必须分开说。
    // 修前 E 盘的越界目标会被报成 [sys:c:\windows]，用户照着这句话去找"哪里碰了
    // Windows 目录"，永远找不到原因——正确的拦截配了个错误的解释。
    let reason = if hit.pattern == crate::agent::engine::policy::OUTSIDE_WORKSPACE_SIGNAL {
        format!(
            "{tool} 的目标 {} 越出了授权工作区（根：{}）。模式「{}」按能力放行这一档的动作，但越过边界这一次要你点头",
            hit.target,
            workspace.unwrap_or("未绑定"),
            mode.label()
        )
    } else {
        format!(
            "{tool} 的目标 {} 命中受保护信号 [{}:{}]。模式「{}」按能力放行这一档的动作，但这一次要你点头",
            hit.target, hit.category, hit.pattern, mode.label()
        )
    };
    Some(Escalation { reason })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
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

    const WS: &str = "E:\\proj";

    fn esc(mode: RunMode, edge: Option<EdgeOp>, args: Value) -> Option<Escalation> {
        escalate(mode, "native__write_file", edge, &args, Some(WS))
    }

    #[test]
    fn escalation_is_the_only_thing_stopping_an_env_write_at_controlled() {
        // 先证明矩阵放行：受控档下 write_file 的档位是 WorkspaceWrite ⇒ Execute。
        // 也就是说一旦升档被删掉，这一下就是静默改凭据文件——本测试钉住这条依赖。
        assert!(matches!(
            decide(RunMode::Controlled, E::WorkspaceWrite, "native__write_file"),
            Gate::Execute
        ));
        let e = esc(RunMode::Controlled, Some(EdgeOp::Wrote), json!({"path": ".env", "content": "A=1"}))
            .expect("受控档写 .env 必须升档");
        assert!(e.reason.contains(".env") && e.reason.contains("受控执行"), "{}", e.reason);
        // 原因要点名命中的是哪条信号，否则卡片上只说"危险"，用户没法判断。
        assert!(e.reason.contains("[credential:.env]"), "{}", e.reason);
    }

    #[test]
    fn escalation_leaves_ordinary_source_files_alone() {
        // 误升档 = 每写一个文件弹一张卡，等于把 M1-2 的免审收益全部退回去。
        for path in [
            "src/a.ts",
            "E:\\proj\\src\\components\\a.tsx",
            "docs/README.md",
            "E:\\proj\\.workspace\\notes.md",
        ] {
            assert!(
                esc(RunMode::Controlled, Some(EdgeOp::Wrote), json!({"path": path})).is_none(),
                "{path} 不该升档"
            );
        }
    }

    #[test]
    fn escalation_covers_outside_workspace_and_exec_script_content() {
        // 越出工作区根（无信号词，仅凭位置）
        let e = esc(RunMode::Controlled, Some(EdgeOp::Wrote), json!({"path": "D:\\other\\a.txt"}))
            .expect("越出 workspace 必须升档");
        // T1⑤：这条理由必须说"越界"，不能借表里第一条 sys 特征（c:\windows）的名字说话。
        // 修前这里断言的是 reason 含 "sys"——那正是把正确拦截讲成假话的写法。
        assert!(e.reason.contains("越出了授权工作区"), "{}", e.reason);
        assert!(e.reason.contains(WS), "理由里要带上工作区根，用户才看得懂越到哪了：{}", e.reason);
        assert!(
            !e.reason.contains("c:\\windows") && !e.reason.contains("sys:"),
            "纯越界目标不该出现任何系统目录特征：{}",
            e.reason
        );
        // 自治档放行命令本身，但脚本正文里点名 .env 仍要点头（与计划授权同源）
        let cmd = escalate(
            RunMode::WorkspaceAuto,
            "native__execute_command",
            Some(EdgeOp::Exec),
            &json!({"command": "cat .env && rm -rf dist"}),
            Some(WS),
        )
        .expect("自治档里命令命中受保护路径必须升档");
        assert!(cmd.reason.contains(".env"), "{}", cmd.reason);
    }

    /// T1⑤ 的另一半：路径里**真的**出现系统目录特征时，理由要指到那条特征，
    /// 不能被"越界"这条更笼统的说法盖掉——两者都给结论，但只有前者更可操作。
    #[test]
    fn system_directory_pattern_is_reported_as_itself_not_as_boundary() {
        let e = escalate(
            RunMode::WorkspaceAuto,
            "native__write_file",
            Some(EdgeOp::Wrote),
            &json!({"path": "C:\\Windows\\System32\\drivers\\etc\\hosts"}),
            Some(WS),
        )
        .expect("系统目录必须升档");
        assert!(e.reason.contains("[sys:c:\\windows]"), "{}", e.reason);
        assert!(!e.reason.contains("越出了授权工作区"), "{}", e.reason);
    }

    #[test]
    fn full_access_keeps_its_promise_and_no_edge_means_no_opinion() {
        // 完全权限：连 .env 也不弹卡——那一档的文案就是这么承诺的。
        assert!(esc(RunMode::FullAccess, Some(EdgeOp::Wrote), json!({"path": ".env"})).is_none());
        // 无边映射的工具（插件 custom__*）没有可评估的目标，不发表意见。
        assert!(esc(RunMode::Controlled, None, json!({"path": ".env"})).is_none());
        // 没有 workspace 时不猜边界：相对路径视为工作区内。
        assert!(
            escalate(RunMode::Controlled, "t", Some(EdgeOp::Wrote), &json!({"path": "src/a.ts"}), None).is_none()
        );
    }
}
