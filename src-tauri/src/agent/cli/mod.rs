//! CLI 智能体子系统的入口（《CLI智能体接入方案》§3.2 · 批次 B17 / 阶段 S1）。
//!
//! S1 只交付**协议层与进程层**两块能力：
//!  - `cli::process`：子进程 + 三条 stdio 管道 + 杀树 + 有界诊断缓冲（§4.2）；
//!  - `cli::acp`：ACP 报文层（分帧 / id 配对 / 到达序 / 反向请求 / **D1 闸门**，§4.3 + §4.3b）。
//!
//! 这里刻意**不做 `pub use` 再导出**：crate 根是 `mod agent;`（私有模块），
//! 再导出的名字在本 crate 内没有消费方，只会变成 `unused_imports`；
//! 引用请走全路径 `crate::agent::cli::acp::…` / `crate::agent::cli::process::…`。
//!
//! **本目录当前没有任何生产调用点**——旁路接入（`runtime.rs`）、落库、事件映射
//! （`translator.rs`）是 B18（方案 §6 S2）的活。收工口径请写"S1 协议层落地，未接调用点"，
//! **不许写"CLI 接入完成"**（§6 S1 验收条的状态上限）。
//!
//! §3.2 给 `mod.rs` 安排的 `CliAgentConfig` 类型**本批刻意不建**：它的数据源是
//! `agent_info.cli_config` 那一列，而加列属 v54 迁移 = B18 的范围。S1 先放一个读不到数据的
//! 配置结构体，只会让 B18 误以为"已经有人建过了"。该类型请由 B18 在此处落地。

#[allow(dead_code)] // S1 只建能力、不接调用点（§6 S1 边界）。B18 接上 session_runner 后请删这两行豁免。
pub mod acp;
#[allow(dead_code)] // 同上，B18 接线后删。
pub mod process;
