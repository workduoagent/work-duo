//! 执行引擎主链路：ReAct 循环、DAG 流水线、规划、意图、上下文、工具契约与原生工具、
//! 风险策略、客观校验、执行图、会话压缩。

pub mod config_loader;
pub mod context;
pub mod graph;
/// 运行中追加引导（T5-b）：单 Agent 的插话信箱 + 审计落表 `agent_run_inject`。
pub mod guidance;
pub mod llm;
pub mod intent;
pub mod native;
pub mod pipeline;
pub mod protocol;
pub mod planner;
pub mod policy;
pub mod round_compactor;
/// 三层指令装载（全局 / 仓库 / 子目录），AgentStudio 升级 M2。仅起播时装一次，见模块注释。
pub mod rules;
pub mod runtime;
pub mod simple_chat;
pub mod tool_round;
pub mod token_estimate;
pub mod tools;
pub mod verifier;
