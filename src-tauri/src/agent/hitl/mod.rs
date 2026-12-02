//! 人机门禁（HITL）：高危工具审批、计划审批、方案选择、步骤恢复。
//! `gate` 是判定唯一收口点（运行模式 × 副作用档位），其余模块负责挂起与回传。

pub mod approval;
pub mod choice;
pub mod gate;
pub mod plan_approval;
pub mod recovery;
