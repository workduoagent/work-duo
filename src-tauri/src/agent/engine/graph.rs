//! 单 Agent 统一实体图（Knowledge Graph）。
//!
//! 设计定位（见《单 Agent 统一实体图 · 完整设计方案》）：
//!  - 图是 Agent 的**运行时数据模型**，不是事后索引；
//!  - Planner 写图，流水线在图上调度，工具执行写图，恢复改图；
//!  - 图即持久化——内存 HashMap 为主存储，JSONL 追加为持久化层，不再有「内存状态 + 另存一份」双轨。
//!
//! 本模块是地基：不依赖任何其它 agent 模块（除 `types` 的产物引用类型），
//! 被 pipeline / planner / runtime / artifacts / context 消费。
//!
//! 并发安全：单 Agent 路径下 pipeline 是单线程 `join_all`，所有图变更发生在主循环（同一 task 内串行），
//! 无需锁。JSONL 追加语义提供崩溃恢复：同一节点 id 多次出现，后行覆盖前行（加载时按行序合并）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};

use serde_json::json;
use serde_json::Value;

use crate::agent::types::ArtifactRef;
use crate::agent::types::PlanDAG;
use crate::agent::types::PlanSubTask;
use crate::agent::types::SuccessCriterion;

/// `.wd_mem` 下的图目录。
const GRAPH_DIR: &str = "graph";
const NODES_FILE: &str = "nodes.jsonl";
const EDGES_FILE: &str = "edges.jsonl";
const INDEX_FILE: &str = "_index.json";
const SESSIONS_SUBDIR: &str = "sessions";

/// 节点种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeKind {
    Session,
    Task,
    Artifact,
    FileRef,
    Memory,
    Prompt,
}

/// 边关系。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeRelation {
    /// Session ← Prompt
    TriggeredBy,
    /// Task ← Task（父子）
    Contains,
    /// Task → Task（DAG 依赖）
    DependsOn,
    /// Task → Artifact
    Produced,
    /// Task → FileRef（读）
    Read,
    /// Task → FileRef（写）
    Wrote,
    /// Task → Memory
    Learned,
    /// Task → Session
    BelongsTo,
}

/// 图节点。各 kind 的领域字段全部放在 `props`（扁平序列化，加载时归并）。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphNode {
    pub id: String,
    pub kind: NodeKind,
    #[serde(flatten)]
    pub props: Value,
    pub created_at: i64,
    pub updated_at: i64,
}

/// 图边。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphEdge {
    pub id: String,
    pub from: String,
    pub to: String,
    pub relation: EdgeRelation,
    pub created_at: i64,
}

/// 任务上下文聚合结果（替代旧的 `pipeline_context_summary` 字符串）。
#[derive(Debug, Clone, Default)]
pub struct TaskContext {
    /// 前序步骤已交付产物摘要（含会话 initial_context 作为基底），
    /// 供本轮子任务 prompt 注入「前序步骤已交付产物」。
    pub prior_summary: String,
    /// 本任务经恢复「接管/重试」写入的补充指示（guidance）。
    pub guidance: String,
}

/// 断点续跑的恢复源快照（`KnowledgeGraph::resume_source` 的产物）。
///
/// 之所以是一次性快照而不是让续跑流程直接持图：`run_task` 起来后会再调一次
/// `plan_to_graph`，那一步会把同会话的旧节点整体置 `obsolete`（P5 销毁性）。
/// 续跑必须在**动图之前**把要的东西全读干净，读出来的这份就是唯一依据。
#[derive(Debug, Clone)]
pub struct ResumeSource {
    /// 恢复出的计划正本（含已闭环步骤，流水线据 `pre_completed` 跳过它们）。
    pub plan: PlanDAG,
    /// 已闭环（completed / skipped）的步骤 task_id。
    pub pre_completed: Vec<String>,
    /// 已闭环步骤的真实产出摘要，作为产物管道基底喂给未完成的步骤。
    pub initial_context: String,
    /// 非 obsolete 的步骤总数（用来判"这次运行其实已经跑完了"）。
    pub total_steps: usize,
    /// 是不是靠"节点没有 runId"兜上来的（v51 之前的旧图）。
    /// 调用方必须据此再核一次归属，否则同会话后来那次的计划会被当成这次的。
    pub legacy: bool,
}

/// 统一实体图。
pub struct KnowledgeGraph {
    /// 持久化根目录（`.wd_mem/graph/`）。`None` 表示纯内存态（无工作空间，不落盘）。
    base_dir: Option<PathBuf>,
    nodes: HashMap<String, GraphNode>,
    edges: HashMap<String, GraphEdge>,
    /// 邻接索引：node_id → 出边 id 列表（from 方向）。
    adj_from: HashMap<String, Vec<String>>,
    /// 邻接索引：node_id → 入边 id 列表（to 方向）。
    adj_to: HashMap<String, Vec<String>>,
    /// id 生成序列。
    seq: AtomicU64,
    /// F034：`_index.json` 节流——距上次落盘不足 `INDEX_THROTTLE_MS` 时只标脏，
    /// 由后续调用或 `flush_index` 补写。避免「每个工具轮都全量序列化 N 个节点 +
    /// 整文件写」的 O(N²) 落盘（长会话节点数可达数百，每轮工具调用触发 1-2 次）。
    index_dirty: AtomicBool,
    /// 上次 `_index.json` 落盘时刻（epoch ms）。
    index_last_written: AtomicI64,
}

/// `_index.json` 节流窗口（ms）。
const INDEX_THROTTLE_MS: u64 = 2_000;

impl KnowledgeGraph {
    /// 打开（或新建）某工作空间下的实体图。
    ///
    /// `workspace_root` 为 `None` 时返回**纯内存态**图（不落盘，进程结束即弃），
    /// 用于无工作空间的复合任务（极少路径，保证不崩）。
    /// 否则在 `{workspace_root}/.wd_mem/graph/` 下加载已有 JSONL（崩溃恢复：后行覆盖前行），
    /// 并构建内存索引。
    pub fn open(workspace_root: Option<&str>) -> Result<KnowledgeGraph, String> {
        let mut g = KnowledgeGraph {
            base_dir: None,
            nodes: HashMap::new(),
            edges: HashMap::new(),
            adj_from: HashMap::new(),
            adj_to: HashMap::new(),
            seq: AtomicU64::new(0),
            index_dirty: AtomicBool::new(false),
            index_last_written: AtomicI64::new(0),
        };
        let base = match workspace_root {
            Some(w) => {
                let b = Path::new(w).join(".wd_mem").join(GRAPH_DIR);
                std::fs::create_dir_all(&b)
                    .map_err(|e| format!("创建 .wd_mem/graph 目录失败: {}", e))?;
                // 子目录：会话快照
                let _ = std::fs::create_dir_all(b.join(SESSIONS_SUBDIR));
                Some(b)
            }
            None => None,
        };

        if let Some(ref b) = base {
            g.load_nodes(b)?;
            g.load_edges(b)?;
            // seq 续接：避免与已存在 id 碰撞（n_{epoch}_{seq} 中 seq 取现有最大 +1）。
            let max_seq = g
                .nodes
                .keys()
                .filter_map(|k| k.rsplit('_').next())
                .filter_map(|s| s.parse::<u64>().ok())
                .max()
                .unwrap_or(0);
            g.seq = AtomicU64::new(max_seq + 1);
        }
        g.base_dir = base;
        Ok(g)
    }

    fn load_nodes(&mut self, base: &Path) -> Result<(), String> {
        let path = base.join(NODES_FILE);
        if !path.exists() {
            return Ok(());
        }
        let content = std::fs::read_to_string(&path)
            .map_err(|e| format!("读取 nodes.jsonl 失败: {}", e))?;
        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            match serde_json::from_str::<GraphNode>(line) {
                Ok(node) => {
                    self.nodes.insert(node.id.clone(), node);
                }
                Err(e) => {
                    tracing::warn!("[graph] nodes.jsonl 存在无法解析的行，跳过：{e}");
                }
            }
        }
        Ok(())
    }

    fn load_edges(&mut self, base: &Path) -> Result<(), String> {
        let path = base.join(EDGES_FILE);
        if !path.exists() {
            return Ok(());
        }
        let content = std::fs::read_to_string(&path)
            .map_err(|e| format!("读取 edges.jsonl 失败: {}", e))?;
        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            match serde_json::from_str::<GraphEdge>(line) {
                Ok(edge) => {
                    self.insert_adj(&edge);
                    self.edges.insert(edge.id.clone(), edge);
                }
                Err(e) => {
                    tracing::warn!("[graph] edges.jsonl 存在无法解析的行，跳过：{e}");
                }
            }
        }
        Ok(())
    }

    fn insert_adj(&mut self, edge: &GraphEdge) {
        self.adj_from
            .entry(edge.from.clone())
            .or_default()
            .push(edge.id.clone());
        self.adj_to
            .entry(edge.to.clone())
            .or_default()
            .push(edge.id.clone());
    }

    /// 生成唯一 id（`{prefix}_{epochMs}_{seq}`）。
    fn next_id(&self, prefix: &str) -> String {
        let n = self.seq.fetch_add(1, Ordering::Relaxed);
        format!("{}_{}_{}", prefix, now_ms(), n)
    }

    /// 创建节点，写入内存并追加一行 JSONL，更新索引。返回节点 id。
    pub fn create_node(&mut self, kind: NodeKind, props: Value) -> String {
        let id = self.next_id("n");
        let now = now_ms();
        let node = GraphNode {
            id: id.clone(),
            kind,
            props,
            created_at: now,
            updated_at: now,
        };
        self.nodes.insert(id.clone(), node);
        self.persist_node(&id);
        self.write_index();
        id
    }

    /// 更新节点 props（浅合并补丁），追加一行 JSONL（覆盖语义），更新索引。
    pub fn update_node(&mut self, id: &str, patch: Value) {
        let changed = if let Some(node) = self.nodes.get_mut(id) {
            if let (Some(obj), Some(patch_obj)) = (node.props.as_object_mut(), patch.as_object()) {
                for (k, v) in patch_obj {
                    obj.insert(k.clone(), v.clone());
                }
            }
            node.updated_at = now_ms();
            true
        } else {
            false
        };
        if changed {
            self.persist_node(id);
            self.write_index();
        }
    }

    /// 设置任务节点状态（便捷方法）。
    pub fn set_task_status(&mut self, id: &str, status: &str) {
        self.update_node(id, json!({ "status": status }));
    }

    /// 创建边，写入内存并追加 JSONL。
    pub fn create_edge(&mut self, from: &str, to: &str, relation: EdgeRelation) -> String {
        let id = self.next_id("e");
        let edge = GraphEdge {
            id: id.clone(),
            from: from.to_string(),
            to: to.to_string(),
            relation,
            created_at: now_ms(),
        };
        self.insert_adj(&edge);
        self.edges.insert(id.clone(), edge);
        self.persist_edge(&id);
        id
    }

    fn persist_node(&self, id: &str) {
        if let Some(base) = &self.base_dir {
            if let Some(node) = self.nodes.get(id) {
                let line = match serde_json::to_string(node) {
                    Ok(l) => l,
                    Err(e) => {
                        tracing::warn!("[graph] 序列化节点失败（{}）：{}", id, e);
                        return;
                    }
                };
                append_line(&base.join(NODES_FILE), &line);
            }
        }
    }

    fn persist_edge(&self, id: &str) {
        if let Some(base) = &self.base_dir {
            if let Some(edge) = self.edges.get(id) {
                if let Ok(line) = serde_json::to_string(edge) {
                    append_line(&base.join(EDGES_FILE), &line);
                }
            }
        }
    }

    /// 写 `_index.json`（轻量摘要，可全量注入 system prompt）。
    ///
    /// F034 两项修复：
    ///  1. **节流**：`index_dirty` + `index_last_written` 使其成为「标脏 + 按窗口补写」
    ///     而非每次调用都全量序列化 N 个节点并整文件覆写（O(N²) 落盘）。
    ///     节点变更只标脏，窗口内重复调用直接返回；`flush_index` 强制补写。
    ///  2. **原子替换**：先写同目录临时文件再 `fs::rename` 覆盖——中途失败/崩溃
    ///     只会留下无人读取的 `.tmp`，不会把索引写成半截 JSON。
    fn write_index(&self) {
        self.index_dirty.store(true, Ordering::Relaxed);
        let now = now_ms();
        let last = self.index_last_written.load(Ordering::Relaxed);
        // 首次（last == 0）或已超节流窗口 → 立即落盘
        // （now_ms() 返回 i64，差值用 i64 比较后与阈值换算）
        if last != 0 && (now - last) < INDEX_THROTTLE_MS as i64 {
            return;
        }
        self.flush_index();
    }

    /// 强制把 `_index.json` 落盘（跳过节流窗口）。会话收尾时应调用，
    /// 确保最后一批节点变更进入索引。
    pub fn flush_index(&self) {
        if !self.index_dirty.swap(false, Ordering::Relaxed) {
            return;
        }
        let Some(base) = &self.base_dir else { return };
        {
            let mut nodes_idx = serde_json::Map::new();
            for (id, node) in &self.nodes {
                let mut entry = serde_json::Map::new();
                entry.insert(
                    "kind".into(),
                    json!(match node.kind {
                        NodeKind::Session => "session",
                        NodeKind::Task => "task",
                        NodeKind::Artifact => "artifact",
                        NodeKind::FileRef => "file_ref",
                        NodeKind::Memory => "memory",
                        NodeKind::Prompt => "prompt",
                    }),
                );
                if let Some(v) = node.props.get("title").or_else(|| node.props.get("path")) {
                    entry.insert("title".into(), v.clone());
                }
                if let Some(v) = node.props.get("status") {
                    entry.insert("status".into(), v.clone());
                }
                if let Some(v) = node.props.get("step") {
                    entry.insert("step".into(), v.clone());
                }
                if let Some(v) = node.props.get("sessionId") {
                    entry.insert("sessionId".into(), v.clone());
                }
                nodes_idx.insert(id.clone(), Value::Object(entry));
            }
            let sessions = self
                .nodes
                .values()
                .filter(|n| n.kind == NodeKind::Session)
                .count();
            let index = json!({
                "version": 1,
                "updatedAt": now_ms(),
                "nodes": Value::Object(nodes_idx),
                "stats": {
                    "totalNodes": self.nodes.len(),
                    "totalEdges": self.edges.len(),
                    "sessions": sessions,
                }
            });
            if let Ok(s) = serde_json::to_string_pretty(&index) {
                // 原子替换：写同目录 .tmp 再 rename（F034）
                let target = base.join(INDEX_FILE);
                let tmp = base.join(format!("{INDEX_FILE}.tmp"));
                match std::fs::write(&tmp, s.as_bytes()) {
                    Ok(()) => {
                        if let Err(e) = std::fs::rename(&tmp, &target) {
                            // 跨设备/占用等失败：清理 tmp 并留痕，索引保持旧内容（不半截）
                            let _ = std::fs::remove_file(&tmp);
                            tracing::warn!(
                                "[graph] _index.json 原子替换失败（保留旧索引）：{e}"
                            );
                        } else {
                            self.index_last_written.store(now_ms(), Ordering::Relaxed);
                        }
                    }
                    Err(e) => {
                        let _ = std::fs::remove_file(&tmp);
                        tracing::warn!("[graph] _index.json 临时文件写入失败：{e}");
                    }
                }
            }
        }
    }

    /// 生成「仅可见、不负责约束」的图摘要，供注入 system prompt（体积受控）。
    ///
    /// 设计铁律（图驱动约束）：图摘要只让模型「看到」工作区已有哪些文件/步骤，
    /// **不作为执行约束**——是否写文件、写到哪一律以用户指令 + 工具返回 + pipeline 硬校验为准。
    /// 故此处绝不全量注入 `_index.json`（会随历史膨胀），只含：
    ///   1. 全局 stats（节点/边/会话计数，恒定小）；
    ///   2. 当前 session 任务链（该会话的 Task 节点 + 其 Wrote/Read/Produced 文件），按会话隔离、天然有界。
    pub fn system_prompt_digest(&self, session_id: Option<&str>) -> String {
        let sessions = self
            .nodes
            .values()
            .filter(|n| n.kind == NodeKind::Session)
            .count();
        let mut body = String::from(
            "### 工作区实体图摘要（仅可见参考，非约束指令）\n\
             以下是当前工作区统一实体图的精简视图，仅供你了解「已有哪些文件 / 步骤」。\n\
             它不构成执行约束：是否创建 / 修改文件、写到哪一路径，一律以用户指令与工具实际返回为准。",
        );
        body.push_str(&format!(
            "\n全局图统计：节点数={}，边数={}，会话数={}",
            self.nodes.len(),
            self.edges.len(),
            sessions,
        ));
        if let Some(sid) = session_id {
            let tasks: Vec<&GraphNode> = self
                .nodes
                .values()
                .filter(|n| n.kind == NodeKind::Task)
                .filter(|n| n.props.get("sessionId").and_then(|v| v.as_str()) == Some(sid))
                .collect();
            if !tasks.is_empty() {
                body.push_str(&format!("\n\n当前会话任务链（{} 个步骤）：", tasks.len()));
                for t in tasks.iter().take(16) {
                    let title = t.props.get("title").and_then(|v| v.as_str()).unwrap_or("(无标题)");
                    let status = t.props.get("status").and_then(|v| v.as_str()).unwrap_or("?");
                    let step = t.props.get("step").and_then(|v| v.as_i64()).unwrap_or(0);
                    body.push_str(&format!("\n  - 步骤{} [{}] {}：", step, status, title));
                    let mut files: Vec<String> = Vec::new();
                    if let Some(outs) = self.adj_from.get(&t.id) {
                        for eid in outs {
                            if let Some(e) = self.edges.get(eid) {
                                let rel = match e.relation {
                                    EdgeRelation::Wrote => "写",
                                    EdgeRelation::Read => "读",
                                    EdgeRelation::Produced => "产物",
                                    _ => continue,
                                };
                                if let Some(target) = self.nodes.get(&e.to) {
                                    let path = target
                                        .props
                                        .get("path")
                                        .and_then(|v| v.as_str())
                                        .or_else(|| target.props.get("title").and_then(|v| v.as_str()))
                                        .unwrap_or("?");
                                    files.push(format!("{}{}", rel, path));
                                }
                            }
                        }
                    }
                    if files.is_empty() {
                        body.push_str("（暂无文件记录）");
                    } else {
                        body.push_str(&files.join("，"));
                    }
                }
            }
        }
        // 体积保护：超长截断（历史非本会话节点不入，正常不会触发；兜底防异常膨胀）。
        let cap = 1500usize;
        if body.chars().count() > cap {
            let truncated: String = body.chars().take(cap).collect();
            format!("{}\n...（摘要已截断，完整图见 .wd_mem/graph/）", truncated)
        } else {
            body
        }
    }

    /// 读取节点（纯内存，不读盘）。
    pub fn get_node(&self, id: &str) -> Option<&GraphNode> {
        self.nodes.get(id)
    }

    /// 取任务节点 props（仅 Task 节点）。
    fn task_props(&self, id: &str) -> Option<&Value> {
        self.nodes
            .get(id)
            .filter(|n| n.kind == NodeKind::Task)
            .map(|n| &n.props)
    }

    /// 某会话下的全部任务节点 id（按 step 升序）。
    fn session_task_ids(&self, session_id: &str) -> Vec<String> {
        let mut ids: Vec<String> = self
            .nodes
            .iter()
            .filter(|(_, n)| {
                n.kind == NodeKind::Task
                    && n.props.get("sessionId").and_then(|v| v.as_str()) == Some(session_id)
            })
            .map(|(id, _)| id.clone())
            .collect();
        ids.sort_by_key(|id| {
            self.nodes
                .get(id)
                .and_then(|n| n.props.get("step").and_then(|v| v.as_u64()))
                .unwrap_or(0)
        });
        ids
    }

    /// 某会话下的全部任务节点（按 step 升序）。
    pub fn session_tasks(&self, session_id: &str) -> Vec<&GraphNode> {
        self.session_task_ids(session_id)
            .iter()
            .filter_map(|id| self.nodes.get(id))
            .collect()
    }

    /// 会话是否全部闭环（所有任务 status ∈ completed/skipped）。
    pub fn session_all_completed(&self, session_id: &str) -> bool {
        let ids = self.session_task_ids(session_id);
        if ids.is_empty() {
            return false;
        }
        ids.iter().all(|id| {
            let s = self
                .nodes
                .get(id)
                .and_then(|n| n.props.get("status").and_then(|v| v.as_str()))
                .unwrap_or("");
            // obsolete 是二次规划/分支重跑时把上一轮节点置为「已被取代」的终态，
            // 视为已解决，否则会污染「全部闭环」判定（详见 pipeline.rs 死锁分支）。
            s == "completed" || s == "skipped" || s == "obsolete"
        })
    }

    /// 拓扑就绪：status ∈ {pending, retrying} 且全部依赖源任务 status ∈ {completed, skipped}。
    /// 注意 `retrying` 也视为就绪：恢复/自动接管重试把节点置 `retrying` 后回到主循环，
    /// 必须能被重新拾起执行（其前置依赖必然已闭环）；否则会被死锁分支误判为卡死。
    pub fn topo_ready(&self, session_id: &str) -> Vec<String> {
        // F004 双层修复（见 .fix/F004.md）：
        // ① 字段名：写入端 plan_to_graph 写 "dependsOn"（驼峰），读取端此前误读蛇形 "depends_on" → deps 恒空；
        // ② id 命名空间：deps 存的是 planner 层 task_id（"t1"），此前直接拿它查内部节点 id 表（键为 "n_…"）恒 miss。
        //    故先建本会话 taskId→节点 映射再查状态（分支重跑的 obsolete 旧节点不参与解析，避免同名旧节点顶替）。
        let mut by_task: HashMap<String, &GraphNode> = HashMap::new();
        for id in self.session_task_ids(session_id) {
            if let Some(n) = self.nodes.get(&id) {
                let st = n.props.get("status").and_then(|v| v.as_str()).unwrap_or("");
                if st == "obsolete" {
                    continue;
                }
                if let Some(tid) = n.props.get("taskId").and_then(|v| v.as_str()) {
                    by_task.insert(tid.to_string(), n);
                }
            }
        }
        let mut ready = Vec::new();
        for id in self.session_task_ids(session_id) {
            let node = &self.nodes[&id];
            let st = node.props.get("status").and_then(|v| v.as_str()).unwrap_or("");
            if st != "pending" && st != "retrying" {
                continue;
            }
            let deps: Vec<String> = node
                .props
                .get("dependsOn")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let ok = deps.iter().all(|d| {
                by_task.get(d).map_or(false, |n| {
                    let s = n.props.get("status").and_then(|v| v.as_str()).unwrap_or("");
                    s == "completed" || s == "skipped"
                })
            });
            if ok {
                ready.push(id);
            }
        }
        ready
    }

    /// 任务上下文聚合：prior_summary = 会话 initial_context + 前序（step 更小）已完成/跳过任务的产物摘要；
    /// guidance = 本任务节点 guidance 字段。
    pub fn task_context(&self, task_id: &str) -> TaskContext {
        let mut ctx = TaskContext::default();
        let Some(node) = self.nodes.get(task_id) else {
            return ctx;
        };
        let session_id = node
            .props
            .get("sessionId")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let step = node
            .props
            .get("step")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let initial = self.session_initial_context(&session_id);
        let mut parts: Vec<String> = Vec::new();
        if !initial.is_empty() {
            parts.push(initial);
        }
        for id in self.session_task_ids(&session_id) {
            let n = &self.nodes[&id];
            let s = n.props.get("status").and_then(|v| v.as_str()).unwrap_or("");
            if s != "completed" && s != "skipped" {
                continue;
            }
            let st = n.props.get("step").and_then(|v| v.as_u64()).unwrap_or(0);
            if st >= step {
                continue;
            }
            if let Some(sum) = n.props.get("summary").and_then(|v| v.as_str()) {
                if !sum.is_empty() {
                    let title = n
                        .props
                        .get("title")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    parts.push(format!("步骤 {}「{}」产物：{}", st, title, sum));
                }
            }
        }
        // 烧钱护栏（2026-09-18 审计）：prior_summary 会进入后续每一步的每一轮 LLM 请求，
        // 步骤多 / 摘要长时线性膨胀。保尾部裁剪（越靠后的步骤摘要对当前步越重要），
        // 超限截头并注明省略，防止 context 无谓消耗。
        const PRIOR_SUMMARY_MAX_CHARS: usize = 6000;
        let joined = parts.join("\n");
        ctx.prior_summary = if joined.chars().count() > PRIOR_SUMMARY_MAX_CHARS {
            let tail: String = {
                let skip = joined.chars().count() - PRIOR_SUMMARY_MAX_CHARS;
                joined.chars().skip(skip).collect()
            };
            // 避免从字符中段截断语义：丢掉首行残片
            let tail = tail.split_once('\n').map(|(_, r)| r).unwrap_or(&tail).to_string();
            format!("（更早步骤摘要已省略）\n{tail}")
        } else {
            joined
        };
        ctx.guidance = node
            .props
            .get("guidance")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        ctx
    }

    /// 某任务的直接产物（Artifact 节点，经 Produced 边）。
    pub fn task_artifacts(&self, task_id: &str) -> Vec<&GraphNode> {
        let mut out = Vec::new();
        if let Some(edge_ids) = self.adj_from.get(task_id) {
            for eid in edge_ids {
                if let Some(edge) = self.edges.get(eid) {
                    if edge.relation == EdgeRelation::Produced {
                        if let Some(n) = self.nodes.get(&edge.to) {
                            out.push(n);
                        }
                    }
                }
            }
        }
        out
    }

    /// 把成功闭环产物写图：每个 ArtifactRef → ArtifactNode + Produced 边。
    /// 去冗余：若产物路径已是 `FileRef` 节点（即本步 `add_wrote_files` 已登记 Wrote 边，代码/数据文件归 Wrote），
    /// 则跳过 Produced 边 + Artifact 节点——同一文件只挂 Wrote，避免双节点。画廊产物由
    /// `agent-artifact-created` 事件驱动（与图节点无关），`read_artifact` 按路径读文件，均不受此跳过影响。
    pub fn add_produced_artifacts(
        &mut self,
        task_node_id: &str,
        artifacts: &[ArtifactRef],
        workspace: Option<&Path>,
    ) {
        for ar in artifacts {
            let abs = Self::resolve_abs_path(&ar.path, workspace);
            if self.has_file_ref(&abs) {
                tracing::debug!(
                    "[agent] graph: 产物 {abs} 已是 FileRef（Wrote 边），跳过 Produced 边（去冗余）"
                );
                continue;
            }
            let session_id = self
                .nodes
                .get(task_node_id)
                .and_then(|n| n.props.get("sessionId").and_then(|v| v.as_str()))
                .unwrap_or("")
                .to_string();
            let props = json!({
                "path": ar.path,
                "artifactType": ar.artifact_type,
                "mimeType": ar.mime_type,
                "description": ar.description,
                "size": ar.size,
                "sessionId": session_id,
            });
            let art_id = self.create_node(NodeKind::Artifact, props);
            self.create_edge(task_node_id, &art_id, EdgeRelation::Produced);
        }
    }

    /// 把路径归一化为绝对字符串（相对路径按 workspace 拼接），供 `FileRef` / 产物去重比较。
    fn resolve_abs_path(raw: &str, workspace: Option<&Path>) -> String {
        let p = Path::new(raw.trim());
        let abs = if p.is_absolute() {
            p.to_path_buf()
        } else {
            match workspace {
                Some(w) => w.join(p),
                None => p.to_path_buf(),
            }
        };
        abs.to_string_lossy().to_string()
    }

    /// 该绝对路径是否已是 `FileRef` 节点（写文件已登记 Wrote 边）。
    fn has_file_ref(&self, abs: &str) -> bool {
        self.nodes.values().any(|n| {
            n.kind == NodeKind::FileRef && n.props.get("path").and_then(|v| v.as_str()) == Some(abs)
        })
    }

    /// 抽取：为某路径确保一个 `FileRef` 节点存在（同路径复用同一节点，避免重复建点），返回节点 id。
    /// 阶段二图驱动：读/写文件都登记到同一 `FileRef` 节点，便于后续查询「某文件被哪些步骤读/写」。
    fn ensure_file_ref(&mut self, raw: &str, session_id: &str, workspace: Option<&Path>) -> String {
        let abs_str = Self::resolve_abs_path(raw, workspace);
        for n in self.nodes.values() {
            if n.kind == NodeKind::FileRef
                && n.props.get("path").and_then(|v| v.as_str()) == Some(&abs_str)
            {
                return n.id.clone();
            }
        }
        let props = json!({ "path": abs_str, "sessionId": session_id });
        self.create_node(NodeKind::FileRef, props)
    }

    /// 把本步工具实际写出的文件（write_file/edit_file 的真实落盘路径）写图：
    /// 每个路径 → FileRef 节点（复用 ensure_file_ref）+ Wrote 边。
    /// 与 `add_produced_artifacts`（画廊产物，Produced 边）区分：代码/数据文件归 Wrote，画廊产物归 Produced。
    /// 此处用的是工具执行层的真实产出，是「图驱动约束」的权威来源（非模型 summary 文本抽取）。
    pub fn add_wrote_files(&mut self, task_node_id: &str, files: &[String], workspace: Option<&Path>) {
        let session_id = self
            .nodes
            .get(task_node_id)
            .and_then(|n| n.props.get("sessionId").and_then(|v| v.as_str()))
            .unwrap_or("")
            .to_string();
        for raw in files {
            let fid = self.ensure_file_ref(raw, &session_id, workspace);
            self.create_edge(task_node_id, &fid, EdgeRelation::Wrote);
        }
    }

    /// 把本步工具实际读取的文件（read_file 的真实路径）写图：
    /// 每个路径 → FileRef 节点（复用 ensure_file_ref）+ Read 边。
    /// 记录「哪一步读了哪些文件」，为阶段二 `native__query_graph` 检索与跨步上下文提供真实数据。
    pub fn add_read_files(&mut self, task_node_id: &str, files: &[String], workspace: Option<&Path>) {
        let session_id = self
            .nodes
            .get(task_node_id)
            .and_then(|n| n.props.get("sessionId").and_then(|v| v.as_str()))
            .unwrap_or("")
            .to_string();
        for raw in files {
            let fid = self.ensure_file_ref(raw, &session_id, workspace);
            self.create_edge(task_node_id, &fid, EdgeRelation::Read);
        }
    }

    /// 按关键词搜索节点（标题/描述/路径模糊匹配），可选 kind 过滤。
    /// 设计内查询 API（供前端图浏览/检索使用），当前流水线主干尚未接调用方，标记 allow。
    #[allow(dead_code)]
    pub fn search(&self, keyword: &str, kind: Option<NodeKind>, limit: usize) -> Vec<&GraphNode> {
        let kw = keyword.to_lowercase();
        let mut out: Vec<&GraphNode> = self
            .nodes
            .values()
            .filter(|n| kind.map(|k| k == n.kind).unwrap_or(true))
            .filter(|n| {
                if kw.is_empty() {
                    return true;
                }
                let hay = match n.kind {
                    NodeKind::Task => n
                        .props
                        .get("title")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_lowercase(),
                    NodeKind::Artifact | NodeKind::FileRef => n
                        .props
                        .get("path")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_lowercase(),
                    _ => n
                        .props
                        .get("title")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_lowercase(),
                };
                hay.contains(&kw)
            })
            .take(limit)
            .collect();
        out.sort_by_key(|n| n.created_at);
        out
    }

    /// 反查某会话下指定 task_id（PlanSubTask.task_id）对应的图节点 id。
    pub fn find_task_node(&self, session_id: &str, task_id: &str) -> Option<String> {
        // 🔴 同 `topo_ready`（F004 ②）一样跳过 obsolete：`session_task_ids` 只按 step 排序，
        // 而二次规划/分支重跑/续跑之后，**新旧两批节点的 step 与 taskId 完全同名**。
        // 漏这一条时 `find_task_status` 会把状态改到那个已经被作废的旧节点上，
        // 当前那份计划的同名步骤纹丝不动——真机实测（2026-12-04 T5-c）：续跑明明带着
        // `pre_completed=[t1]`，t1 还是被重跑了一遍（台账显示 doneSteps=1，图里却是 0）。
        // 症状不是报错，而是"已经做完的活白做第二次"，并且续跑带来的基底与重做结果
        // 谁赢不确定——正是 F004 那条注释说的"避免同名旧节点顶替"，只是当时只修了 topo_ready。
        self.session_task_ids(session_id)
            .into_iter()
            .filter(|id| {
                self.nodes
                    .get(id)
                    .and_then(|n| n.props.get("status").and_then(|v| v.as_str()))
                    != Some("obsolete")
            })
            .find(|id| {
                self.nodes
                    .get(id)
                    .and_then(|n| n.props.get("taskId").and_then(|v| v.as_str()))
                    == Some(task_id)
            })
    }

    /// 读取会话目标摘要（goal_summary）。
    /// 注：最终答复已不再前置该摘要（去用户问题重复），此方法保留供后续检索/调试使用。
    #[allow(dead_code)]
    pub fn session_goal(&self, session_id: &str) -> String {
        self.nodes
            .values()
            .find(|n| {
                n.kind == NodeKind::Session
                    && n.props.get("sessionId").and_then(|v| v.as_str()) == Some(session_id)
            })
            .and_then(|n| n.props.get("goalSummary").and_then(|v| v.as_str()))
            .unwrap_or("")
            .to_string()
    }

    /// 读取会话 initial_context（分支重跑基底）。
    fn session_initial_context(&self, session_id: &str) -> String {
        self.nodes
            .values()
            .find(|n| {
                n.kind == NodeKind::Session
                    && n.props.get("sessionId").and_then(|v| v.as_str()) == Some(session_id)
            })
            .and_then(|n| n.props.get("initialContext").and_then(|v| v.as_str()))
            .unwrap_or("")
            .to_string()
    }

    /// 设置会话 initial_context（分支重跑：run_task 在 plan_to_graph 后写入）。
    pub fn set_session_initial_context(&mut self, session_id: &str, initial_context: &str) {
        if let Some(id) = self
            .nodes
            .values()
            .find(|n| {
                n.kind == NodeKind::Session
                    && n.props.get("sessionId").and_then(|v| v.as_str()) == Some(session_id)
            })
            .map(|n| n.id.clone())
        {
            self.update_node(&id, json!({ "initialContext": initial_context }));
        }
    }

    /// 将 PlanDAG 写入图：每个 step → TaskNode（含 depends_on 边、BelongsTo 边），
    /// SessionNode 承载 goal_summary/initialContext。同 sessionId 旧节点置 obsolete（支持分支重跑）。
    pub fn plan_to_graph(&mut self, plan: &PlanDAG, session_id: &str, run_id: &str) {
        // 分支重跑/二次规划：把同会话旧节点置 obsolete，避免 topo_ready 混入上一轮任务。
        for id in self.session_task_ids(session_id) {
            self.set_task_status(&id, "obsolete");
        }
        let session_node_ids: Vec<String> = self
            .nodes
            .iter()
            .filter(|(_, n)| {
                n.kind == NodeKind::Session
                    && n.props.get("sessionId").and_then(|v| v.as_str()) == Some(session_id)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in session_node_ids {
            self.set_task_status(&id, "obsolete");
        }

        let session_id_node = self.create_node(
            NodeKind::Session,
            json!({
                "title": plan.goal_summary,
                "status": "running",
                "intent": "COMPOSITE_TASK",
                "riskLevel": "low",
                "sessionId": session_id,
                "runId": run_id,
                "goalSummary": plan.goal_summary,
                "initialContext": "",
            }),
        );

        let mut node_ids: HashMap<String, String> = HashMap::new();
        for t in &plan.tasks {
            let node_id = self.create_node(
                NodeKind::Task,
                json!({
                    "title": t.title,
                    "description": t.description,
                    "status": "pending",
                    "step": t.step,
                    "sessionId": session_id,
                    // v51（T5-c 断点续跑）：这份计划由哪一次运行写进来。续跑要按
                    // (session, run) 精确找回"那次跑的计划"——只按 session 找会捞到同会话
                    // 后来那一次的计划，那才是真正"静默从错上下文续跑"。
                    "runId": run_id,
                    "taskId": t.task_id,
                    "dependsOn": t.depends_on,
                    "successCriteria": t.success_criteria,
                    // B01·F-T6-04：只读勘查步标记落图（task_to_plan 读回；画布/聚合也可读）。
                    "readOnly": t.read_only,
                    "guidance": null,
                    "retryCount": 0,
                    "summary": null,
                    "failureReason": null,
                    "tokenInput": 0,
                    "tokenOutput": 0,
                    "durationMs": null,
                    "startedAt": null,
                    "completedAt": null,
                }),
            );
            node_ids.insert(t.task_id.clone(), node_id.clone());
            self.create_edge(&session_id_node, &node_id, EdgeRelation::BelongsTo);
        }
        for t in &plan.tasks {
            if let Some(nid) = node_ids.get(&t.task_id) {
                for dep in &t.depends_on {
                    if let Some(dnid) = node_ids.get(dep) {
                        self.create_edge(dnid, nid, EdgeRelation::DependsOn);
                    }
                }
            }
        }
    }

    /// 从任务节点 props 重建 PlanSubTask（供 run_subtask 调度）。
    pub fn task_to_plan(&self, id: &str) -> Option<PlanSubTask> {
        let props = self.task_props(id)?;
        let step = props.get("step").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        let task_id = props
            .get("taskId")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let title = props
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let description = props
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let success_criteria: Vec<SuccessCriterion> = props
            .get("successCriteria")
            .and_then(|v| serde_json::from_value::<Vec<SuccessCriterion>>(v.clone()).ok())
            .unwrap_or_default();
        let depends_on: Vec<String> = props
            .get("dependsOn")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
            .unwrap_or_default();
        // B01·F-T6-04：只读勘查步标记随计划落图（planner 写 readOnly 进 props），
        // 旧图无该属性 → false（写类），行为不变。
        let read_only = props
            .get("readOnly")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        Some(PlanSubTask {
            step,
            task_id,
            title,
            description,
            success_criteria,
            depends_on,
            read_only,
        })
    }

    /// 断点续跑的恢复源（T5-c · 方案附录 E.2 第 1 步）。
    ///
    /// 形状照小分队 `resume_squad_session`（那边从 `contract_json` 恢复、done 节点跳过）——
    /// 那是本仓唯一一套已验证的跨进程续跑实现，单 Agent 侧的等价物就是这个函数 +
    /// `commands::resume_run`。**不新增表、不加检查点列**：每步状态本来就在图里增量落盘
    /// （`set_task_status` → `persist_node`），再抄一份进 `agent_run` 就是第二份真相（E.3）。
    ///
    /// 三条过滤条件，每条都对应一个"静默错续跑"的形态：
    ///  ① `status != "obsolete"`：`plan_to_graph` 是销毁性的（P5），同会话后来那次任务会把
    ///     这份计划的节点置 obsolete。已被取代的计划**不能**接着跑——那是在跑别人的任务。
    ///  ② `runId == 本次要续的 run`：只按 session 找，捞到的是同会话**当前**那份计划，
    ///     不是被中断那一份。runId 是本批新写进图节点的（v51 之前的旧图没有，见 ③）。
    ///  ③ 旧图兜底：没有 runId 的节点只在该 run 确属这张图里最新一次运行时才可采信
    ///     （调用方拿 `legacy` 去核），否则一律算取不到——宁可说"这次中断续不了"，
    ///     也不许猜一份计划出来跑。
    pub fn resume_source(&self, session_id: &str, run_id: &str) -> Option<ResumeSource> {
        let mut exact: Vec<(String, &GraphNode)> = Vec::new();
        let mut legacy: Vec<(String, &GraphNode)> = Vec::new();
        for id in self.session_task_ids(session_id) {
            let node = match self.nodes.get(&id) {
                Some(n) => n,
                None => continue,
            };
            let status = node.props.get("status").and_then(|v| v.as_str()).unwrap_or("");
            if status == "obsolete" {
                continue;
            }
            match node.props.get("runId").and_then(|v| v.as_str()) {
                Some(rid) if rid == run_id => exact.push((id, node)),
                Some(_) => {}
                None => legacy.push((id, node)),
            }
        }
        let (picked, is_legacy) = if !exact.is_empty() {
            (exact, false)
        } else {
            (legacy, true)
        };
        if picked.is_empty() {
            return None;
        }
        let mut tasks: Vec<crate::agent::types::PlanSubTask> = Vec::with_capacity(picked.len());
        let mut pre_completed: Vec<String> = Vec::new();
        let mut done_lines: Vec<String> = Vec::new();
        for (id, node) in &picked {
            let sub = match self.task_to_plan(id) {
                Some(t) => t,
                None => continue,
            };
            let status = node.props.get("status").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let closed = status == "completed" || status == "skipped";
            if closed {
                pre_completed.push(sub.task_id.clone());
                let title = node.props.get("title").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let summary = node
                    .props
                    .get("summary")
                    .and_then(|v| v.as_str())
                    .unwrap_or("（该步没留下摘要）")
                    .to_string();
                done_lines.push(format!(
                    "步骤{}「{}」（{}）：{}",
                    sub.step,
                    title,
                    if status == "skipped" { "已跳过" } else { "已完成" },
                    summary
                ));
            }
            tasks.push(sub);
        }
        if tasks.is_empty() {
            return None;
        }
        tasks.sort_by_key(|t| t.step);
        let goal = self
            .nodes
            .values()
            .filter(|n| {
                n.kind == NodeKind::Session
                    && n.props.get("sessionId").and_then(|v| v.as_str()) == Some(session_id)
                    && n.props.get("status").and_then(|v| v.as_str()) != Some("obsolete")
            })
            .find(|n| match n.props.get("runId").and_then(|v| v.as_str()) {
                Some(rid) => rid == run_id,
                None => is_legacy,
            })
            .and_then(|n| n.props.get("goalSummary").and_then(|v| v.as_str()))
            .unwrap_or("")
            .to_string();
        let total_steps = tasks.len();
        let initial_context = if done_lines.is_empty() {
            String::new()
        } else {
            format!(
                "【断点续跑 · 先前那次运行已闭环的步骤】
{}
（以上是先前运行留下的结论，直接引用，不要重复产出）",
                done_lines.join("
")
            )
        };
        Some(ResumeSource {
            plan: PlanDAG {
                goal_summary: if goal.trim().is_empty() {
                    tasks
                        .first()
                        .map(|t| t.title.clone())
                        .unwrap_or_else(|| "（续跑：原目标摘要缺失）".to_string())
                } else {
                    goal
                },
                tasks,
            },
            pre_completed,
            initial_context,
            total_steps,
            legacy: is_legacy,
        })
    }

    /// 保存会话子图快照（`graph/sessions/{session_id}.json`）：会话节点 + 其任务 + 产物 + 相关边。
    pub fn snapshot(&self, session_id: &str) {
        // F034：收尾时强制补写索引——节流窗口内被抑制的最后一批节点变更
        // 必须在此落盘，否则会话结束瞬间的变更会滞留内存直到下次写入。
        self.flush_index();
        if let Some(base) = &self.base_dir {
            let session_nodes: Vec<&GraphNode> = self
                .nodes
                .values()
                .filter(|n| {
                    n.kind == NodeKind::Session
                        && n.props.get("sessionId").and_then(|v| v.as_str()) == Some(session_id)
                })
                .collect();
            if session_nodes.is_empty() {
                return;
            }
            let task_ids: Vec<String> = self.session_task_ids(session_id);
            let mut artifact_ids: Vec<String> = Vec::new();
            for tid in &task_ids {
                for a in self.task_artifacts(tid) {
                    artifact_ids.push(a.id.clone());
                }
            }
            let keep: std::collections::HashSet<&String> = session_nodes
                .iter()
                .map(|n| &n.id)
                .chain(task_ids.iter())
                .chain(artifact_ids.iter())
                .collect();
            let nodes: Vec<&GraphNode> = self.nodes.values().filter(|n| keep.contains(&n.id)).collect();
            let edges: Vec<&GraphEdge> = self
                .edges
                .values()
                .filter(|e| keep.contains(&e.from) && keep.contains(&e.to))
                .collect();
            let snap = json!({
                "sessionId": session_id,
                "nodes": nodes,
                "edges": edges,
            });
            if let Ok(s) = serde_json::to_string_pretty(&snap) {
                let _ = std::fs::write(
                    base.join(SESSIONS_SUBDIR).join(format!("{}.json", session_id)),
                    s,
                );
            }
        }
    }
}

/// 追加一行到文件（无则创建）。
///
/// F015：行 + 换行合并**单次** write_all——原两次写入之间进程中断会留下无换行的
/// 半行，与下一次追加拼接成「双 JSON 单行」，load_nodes 解析失败连带丢失后续节点。
/// 另带撕裂尾防御：历史半行（文件末字节非 \n）先补 \n——半行本身已损坏会被
/// load 跳过，但后续行不再与之拼接，节点不再连带丢失。
fn append_line(path: &Path, line: &str) {
    use std::io::{Read, Seek, SeekFrom, Write};
    let mut buf = String::with_capacity(line.len() + 1);
    if let Ok(mut f) = std::fs::OpenOptions::new().read(true).open(path) {
        if f.seek(SeekFrom::End(-1)).is_ok() {
            let mut last = [0u8; 1];
            if f.read_exact(&mut last).is_ok() && last[0] != b'\n' {
                buf.push('\n');
            }
        }
    }
    buf.push_str(line);
    buf.push('\n');
    match std::fs::OpenOptions::new().create(true).append(true).open(path) {
        Ok(mut f) => {
            let _ = f.write_all(buf.as_bytes());
        }
        Err(e) => {
            tracing::warn!("[graph] 追加写 {} 失败：{}", path.display(), e);
        }
    }
}

/// 极简时间戳（毫秒）。
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod topo_tests {
    //! F004 回归：依赖门控 / 环检测 / 前向引用 / skip 兼容（graph.rs 此前零测试覆盖）。
    use super::*;
    use crate::agent::types::{PlanDAG, PlanSubTask};

    /// 构造 PlanDAG：(step, task_id, deps) 三元组列表。
    fn dag(tasks: Vec<(usize, &str, Vec<&str>)>) -> PlanDAG {
        PlanDAG {
            goal_summary: "test".into(),
            tasks: tasks
                .into_iter()
                .map(|(step, task_id, deps)| PlanSubTask {
                    step,
                    task_id: task_id.into(),
                    title: format!("step {step}"),
                    description: String::new(),
                    success_criteria: vec![],
                    depends_on: deps.into_iter().map(String::from).collect(),
                    read_only: false,
                })
                .collect(),
        }
    }

    /// topo_ready 返回的是内部节点 id；按 taskId 反查以便置状态。
    fn task_node_id(g: &KnowledgeGraph, sid: &str, task_id: &str) -> String {
        g.session_tasks(sid)
            .iter()
            .find(|n| n.props.get("taskId").and_then(|v| v.as_str()) == Some(task_id))
            .map(|n| n.id.clone())
            .unwrap_or_else(|| panic!("task node {task_id} not found"))
    }

    #[test]
    fn dependency_gating_releases_in_order() {
        let mut g = KnowledgeGraph::open(None).unwrap();
        let sid = "s-gating";
        g.plan_to_graph(
            &dag(vec![(1, "t1", vec![]), (2, "t2", vec!["t1"]), (3, "t3", vec!["t1", "t2"])]),
            sid,
            "run-gating",
        );

        assert_eq!(g.topo_ready(sid).len(), 1, "首轮只有无依赖的 t1 就绪（依赖门控生效）");

        g.set_task_status(&task_node_id(&g, sid, "t1"), "completed");
        let ready = g.topo_ready(sid);
        assert_eq!(ready.len(), 1, "t1 完成后仅 t2 就绪（t3 仍被 t2 挡住）");
        let t2 = task_node_id(&g, sid, "t2");
        assert!(ready.contains(&t2), "就绪的应是 t2");

        g.set_task_status(&t2, "completed");
        assert_eq!(g.topo_ready(sid).len(), 1, "t3 此时才就绪");

        g.set_task_status(&task_node_id(&g, sid, "t3"), "completed");
        assert!(g.topo_ready(sid).is_empty());
        assert!(g.session_all_completed(sid), "全部完成后拓扑排空");
    }

    #[test]
    fn cycle_deadlock_detectable() {
        let mut g = KnowledgeGraph::open(None).unwrap();
        let sid = "s-cycle";
        g.plan_to_graph(
            &dag(vec![(1, "t1", vec!["t2"]), (2, "t2", vec!["t1"])]),
            sid,
            "run-cycle",
        );
        // 修复前：deps 恒空 → 两个任务都「就绪」，环静默按序跑完假报成功；
        // 修复后：ready 为空且未全完成 → pipeline 死锁分支可触发（诚实报错）。
        assert!(g.topo_ready(sid).is_empty(), "环内节点均不得就绪");
        assert!(!g.session_all_completed(sid));
    }

    #[test]
    fn forward_reference_resolves_causally() {
        let mut g = KnowledgeGraph::open(None).unwrap();
        let sid = "s-forward";
        // 模型违反「只引用前文步骤」软约束：t1 依赖后文的 t2
        g.plan_to_graph(&dag(vec![(1, "t1", vec!["t2"]), (2, "t2", vec![])]), sid, "run-fwdref");
        let t2 = task_node_id(&g, sid, "t2");
        let ready = g.topo_ready(sid);
        assert_eq!(ready.len(), 1, "只有 t2 就绪");
        assert!(ready.contains(&t2), "被前向引用的 t2 先行（因果序正确）");
        g.set_task_status(&t2, "completed");
        assert_eq!(g.topo_ready(sid).len(), 1, "t2 完成后 t1 释放");
    }

    #[test]
    fn skipped_dependency_satisfies() {
        let mut g = KnowledgeGraph::open(None).unwrap();
        let sid = "s-skip";
        g.plan_to_graph(&dag(vec![(1, "t0", vec![]), (2, "t1", vec!["t0"])]), sid, "run-fwd");
        g.set_task_status(&task_node_id(&g, sid, "t0"), "skipped");
        assert_eq!(g.topo_ready(sid).len(), 1, "依赖被 skip 视为满足，t1 可就绪");
    }
    /* ---------------- T5-c 断点续跑：恢复源 ---------------- */

    /// 只读图、按 (session, run) 取计划：`session_tasks` 返回的是**未作废**的节点集合，
    /// 而 `plan_to_graph` 会把同会话旧节点整体置 obsolete（P5 的销毁性）。
    /// 判别性在于"同会话两次运行"这个现场——只按 session 找的实现会在这里给出错误答案。
    #[test]
    fn resume_source_returns_only_the_named_run_plan() {
        let mut g = KnowledgeGraph::open(None).unwrap();
        let sid = "s-resume";
        // 第一次运行：三步，做完第一步就断了。
        g.plan_to_graph(
            &dag(vec![(1, "r1a", vec![]), (2, "r1b", vec!["r1a"]), (3, "r1c", vec!["r1b"])]),
            sid,
            "run-1",
        );
        let n1 = g.find_task_node(sid, "r1a").unwrap();
        g.set_task_status(&n1, "completed");
        g.update_node(&n1, serde_json::json!({ "summary": "已经建好表" }));

        let src = g.resume_source(sid, "run-1").expect("run-1 的计划应当取得到");
        assert_eq!(src.total_steps, 3);
        assert_eq!(src.pre_completed, vec!["r1a".to_string()], "只有真闭环的那步算已完成");
        assert!(!src.legacy, "带 runId 的节点不该走旧图兜底");
        assert_eq!(src.plan.tasks.len(), 3, "计划正本要含已闭环的步骤（依赖关系靠它才连得上）");
        assert!(src.initial_context.contains("已经建好表"), "已闭环步骤的产出摘要必须带进续跑基底");
        assert!(!src.initial_context.contains("r1b"), "没做完的步骤不许混进基底");

        // 同会话第二次运行起来后，第一次那份被作废——此时**不许**再把 run-1 续出来。
        g.plan_to_graph(&dag(vec![(1, "r2a", vec![]), (2, "r2b", vec!["r2a"])]), sid, "run-2");
        assert!(
            g.resume_source(sid, "run-1").is_none(),
            "被后来任务作废的计划不得再被续跑（否则是在静默跑别人的任务）"
        );
        let src2 = g.resume_source(sid, "run-2").expect("run-2 的计划应当取得到");
        assert_eq!(src2.total_steps, 2);
        assert!(src2.pre_completed.is_empty(), "新一次运行从 0 步闭环开始");
        assert!(src2.initial_context.is_empty(), "没有已闭环步骤就不该编出一段基底");
    }

    /// **判别性判据（真机抓出来的洞）**：同一会话两次规划后，`find_task_node` 必须
    /// 命中**当前**那份计划的节点，绝不许回落到被作废的同名旧节点。
    ///
    /// 旧实现没有 obsolete 过滤，而 `session_task_ids` 只按 step 排序、新旧两批 step 与
    /// taskId 完全同名 → 命中的是 HashMap 迭代顺序里碰到的那一个（不确定）。
    /// 后果落在 `runtime.rs` 唯一的生产调用点上：分支重跑/续跑的 `pre_completed`
    /// 被标到作废节点，当前那份计划的这一步仍是 pending，于是**已经做完的活重做一遍**。
    /// 真机 run `run-1796330293079-1`：check 报 doneSteps=1，图里 t1 却是新节点在跑。
    #[test]
    fn find_task_node_never_returns_the_superseded_node() {
        let mut g = KnowledgeGraph::open(None).unwrap();
        let sid = "s-superseded";
        g.plan_to_graph(&dag(vec![(1, "t1", vec![]), (2, "t2", vec!["t1"])]), sid, "run-old");
        let old = g.find_task_node(sid, "t1").unwrap();
        g.set_task_status(&old, "completed");
        // 第二次规划（分支重跑 / 续跑 / 同会话再发一题）：旧节点整批被置 obsolete
        g.plan_to_graph(&dag(vec![(1, "t1", vec![]), (2, "t2", vec!["t1"])]), sid, "run-new");

        let hit = g.find_task_node(sid, "t1").expect("当前计划里应当找得到 t1");
        assert_ne!(hit, old, "同名旧节点顶替了当前计划的节点（pre_completed 会被标到作废节点上）");
        assert_eq!(
            g.nodes.get(&old).and_then(|n| n.props.get("status")).and_then(|v| v.as_str()),
            Some("obsolete"),
            "旧节点应当留在图里当历史，只是不再被当成当前计划"
        );
        // 反向确认修的是行为不是名字：状态标到 hit 上之后，调度必须真的跳过它
        g.set_task_status(&hit, "completed");
        assert!(!g.topo_ready(sid).contains(&hit), "标成 completed 后仍被 topo_ready 拾起");
        assert_eq!(g.topo_ready(sid), vec![g.find_task_node(sid, "t2").unwrap()]);
    }

    /// 全部步骤都闭环 ≠ 可续：这条判据给界面的"没有要接着做的"文案提供事实。
    #[test]
    fn resume_source_reports_all_closed_steps() {
        let mut g = KnowledgeGraph::open(None).unwrap();
        let sid = "s-alldone";
        g.plan_to_graph(&dag(vec![(1, "a", vec![]), (2, "b", vec!["a"])]), sid, "run-x");
        for t in ["a", "b"] {
            let id = g.find_task_node(sid, t).unwrap();
            g.set_task_status(&id, "completed");
        }
        let src = g.resume_source(sid, "run-x").unwrap();
        // 恢复源本身仍然交回计划（要不要拒由调用方判），pre_completed 覆盖全部步骤。
        assert_eq!(src.pre_completed.len(), 2);
        assert_eq!(src.total_steps, 2);
    }

    /// 旧图（节点没有 runId）必须标 `legacy=true`，调用方据此再核归属。
    /// 不标就会把"同会话当前那份计划"当成任何一次运行的计划——静默跑错任务。
    #[test]
    fn resume_source_flags_nodes_without_run_id_as_legacy() {
        let mut g = KnowledgeGraph::open(None).unwrap();
        let sid = "s-legacy";
        g.plan_to_graph(&dag(vec![(1, "l1", vec![])]), sid, "run-legacy");
        // 抹掉 runId，模拟 v51 之前写入的节点。
        let id = g.find_task_node(sid, "l1").unwrap();
        g.update_node(&id, serde_json::json!({ "runId": null }));
        let src = g.resume_source(sid, "run-whatever").expect("无 runId 的节点走兜底分支");
        assert!(src.legacy, "没有 runId 的节点必须标 legacy，交调用方核归属");
        // 兜底只认这一份，且另一条 run 的 id 也能取到（正因如此才要 legacy 标志）
        assert_eq!(src.total_steps, 1);
    }
}

#[cfg(test)]
mod f015_tests {
    use super::*;


    fn tmp_path(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("f015_{tag}_{}.jsonl", std::process::id()))
    }

    /// F015：追加行完整（行尾必有换行），两次追加互不拼接。
    #[test]
    fn append_line_writes_complete_lines() {
        let p = tmp_path("append");
        std::fs::remove_file(&p).ok();
        append_line(&p, "{\"a\":1}");
        append_line(&p, "{\"b\":2}");
        let content = std::fs::read_to_string(&p).unwrap();
        assert_eq!(content, "{\"a\":1}\n{\"b\":2}\n");
        std::fs::remove_file(&p).ok();
    }

    /// F015：撕裂尾防御——历史半行（无换行结尾）先被补 \n，后续行不再与之拼接，
    /// 半行损坏仅丢失自身（load 跳过），不连带污染后续节点。
    #[test]
    fn append_line_repairs_torn_tail() {
        let p = tmp_path("torn");
        // 模拟历史撕裂尾：一个被截断的 JSON 行（无换行）
        std::fs::write(&p, "{\"trunc").unwrap();
        append_line(&p, "{\"ok\":1}");
        let content = std::fs::read_to_string(&p).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines, vec!["{\"trunc", "{\"ok\":1}"], "新行必须独立成行");
        // 语义验证：坏行解析失败被跳过，新行可正常解析
        let parsed: Vec<Result<serde_json::Value, _>> =
            content.lines().map(serde_json::from_str).collect();
        assert!(parsed[0].is_err());
        assert!(parsed[1].is_ok());
        std::fs::remove_file(&p).ok();
    }
}

#[cfg(test)]
mod f034_index_tests {
    //! F034 回归：`_index.json` 节流 + 原子替换。
    //!
    //! 原实现每次 create/update node 都全量序列化 N 个节点并整文件覆写（O(N²) 落盘），
    //! 且 `fs::write` 非原子——中途失败会留下半截 JSON。
    use super::*;

    fn tmp_ws(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("wd_f034_{tag}_{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// 节流窗口内连续变更只落盘一次；`flush_index` 强制补写最后一批。
    #[test]
    fn write_index_is_throttled_and_flushable() {
        let ws = tmp_ws("throttle");
        let mut g = KnowledgeGraph::open(Some(ws.to_str().unwrap())).unwrap();

        // 首次写入应立即落盘
        g.create_node(NodeKind::Task, json!({ "title": "t1" }));
        let idx = ws.join(".wd_mem").join(GRAPH_DIR).join(INDEX_FILE);
        assert!(idx.exists(), "首次变更应立即写出 _index.json");

        // 窗口内连续 5 次变更：文件内容不应每次都变（节流生效）
        let before = std::fs::metadata(&idx).unwrap().len();
        for i in 0..5 {
            g.create_node(NodeKind::Task, json!({ "title": format!("t{i}") }));
        }
        // 强制补写后应包含全部节点
        g.flush_index();
        let body = std::fs::read_to_string(&idx).unwrap();
        for i in 0..5 {
            assert!(
                body.contains(&format!("t{i}")),
                "flush_index 后应包含节流期间新增的节点 t{i}"
            );
        }
        assert!(std::fs::metadata(&idx).unwrap().len() > before);
        std::fs::remove_dir_all(&ws).ok();
    }

    /// 原子替换：正常路径下不留 `.tmp` 残留，且索引是完整 JSON。
    #[test]
    fn write_index_leaves_no_tmp_and_is_valid_json() {
        let ws = tmp_ws("atomic");
        let mut g = KnowledgeGraph::open(Some(ws.to_str().unwrap())).unwrap();
        g.create_node(NodeKind::Task, json!({ "title": "a" }));
        g.flush_index();
        let base = ws.join(".wd_mem").join(GRAPH_DIR);
        let idx = base.join(INDEX_FILE);
        let body = std::fs::read_to_string(&idx).unwrap();
        serde_json::from_str::<serde_json::Value>(&body).expect("_index.json 必须是完整 JSON");
        assert!(
            !base.join(format!("{INDEX_FILE}.tmp")).exists(),
            "成功路径不应留下 .tmp 残留"
        );
        std::fs::remove_dir_all(&ws).ok();
    }
}
