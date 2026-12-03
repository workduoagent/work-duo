//! 角色定义版本化（AgentStudio 升级 M2 · 支柱三「项目与规则」的定义层）。
//!
//! 干什么：把散在 `agent_info` 平铺列 + 五张关联表里的「这个角色是怎么配的」导出一份
//! 四格聚合文档（身份 / 任务与产物 / 门禁 / 能力引用），并在**被某次运行引用**时落一行版本。
//! 表结构见 `src/assets/sql/init.sql` 的 `agent_definition_revision`（schema v46）。
//!
//! 修掉的根因（方案 §2 #12）：角色 22 列零版本，改过 prompt 之后
//! 「上周那次用的哪一版定义」物理上无法回答——运行台账只钉住 16 位摘要，
//! 能判"变没变"，答不出"那一版写了什么"。
//!
//! 三条口径要记住：
//!  1. **只在被引用时落版**：没人用的草稿不落，否则库随编辑无限膨胀（方案 §M2 输入 #3）。
//!     同一份定义反复运行也只有一行——靠"与最新版 digest 相同则复用版本号"实现。
//!  2. **文档正文不含版本号**：版本号进 `revision` 列，不进正文。否则正文自身带版本 ⇒
//!     每次重算 digest 都不同 ⇒ 每跑一轮就落一版，等于没有版本。
//!  3. **取设计时的关联表，不取 `cfg`**：`cfg.skill_tools` 等含会话内临时启停（`@` 提及启用、
//!     面板临时移除）。拿装配结果算版本，"某次会话临时关了个技能"会冒充一次定义变更——
//!     与 M0 真机抓到的"摘要算装配后 cfg.system_prompt 导致同角色两轮不同"是同一类错
//!     （见 `run.rs::RoleSnapshot` 注释）。
//!
//! 平铺列仍是运行时真源：本轮只**新增**版本记录，一个旧列都不删（方案决定 #7 的可逆性列——
//! 删旧列不可逆，要用户点头，且要先双写观察一轮）。

use sqlx::sqlite::SqlitePool;
use sqlx::Row;

use crate::agent::hitl::gate::RunMode;
use crate::agent::run::digest_of;

/// 一次落版的结果。
pub struct Revision {
    pub revision: i64,
}

impl Revision {
    /// 运行台账里角色钉的 digest 取值（`v3`）。
    /// 口径迁移说明：M0 这一列放的是正文摘要（16 位十六进制），M2 起放版本号——
    /// 两者语义一致（都是"钉住当时那一版"），`init.sql` v42 段注释早已预留。
    pub fn label(&self) -> String {
        format!("v{}", self.revision)
    }
}

/// 四格聚合文档正文。**不含版本号**（口径 2）。
pub async fn render(pool: &SqlitePool, agent_id: &str) -> Result<String, String> {
    let row = sqlx::query("SELECT * FROM agent_info WHERE id = ?")
        .bind(agent_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| format!("查询角色定义失败：{e}"))?
        .ok_or_else(|| format!("角色不存在：{agent_id}"))?;

    // 老库可能缺列（升级顺序问题），与 config_loader 同一口径：读不到当空串，不整条失败。
    let col = |name: &str| -> String {
        row.try_get::<Option<String>, _>(name)
            .ok()
            .flatten()
            .unwrap_or_default()
    };

    let mut doc = String::new();
    doc.push_str(&format!("# 角色定义 · {}\n", or_placeholder(&col("name"), "（未命名）")));
    doc.push_str("\n> 本文件由运行台账在起播时导出，是那一版角色的只读还原；改角色请回向导。\n");

    // ---- 格一：身份 ----
    doc.push_str("\n## 身份\n");
    doc.push_str(&format!("- 标识：{}\n", or_placeholder(&col("identifier"), "—")));
    doc.push_str(&format!("- 场景：{}\n", or_placeholder(&col("scenario"), "—")));
    doc.push_str(&format!("- 一句话说明：{}\n", or_placeholder(&col("description"), "—")));
    if !col("appearance").trim().is_empty() {
        doc.push_str(&format!("- 形象设定：{}\n", col("appearance").trim()));
    }
    if !col("welcome_message").trim().is_empty() {
        doc.push_str(&format!("- 开场白：{}\n", col("welcome_message").trim()));
    }
    doc.push_str("\n### 系统提示（落库本体，未含运行期装配追加）\n\n");
    doc.push_str(&or_placeholder(&col("system_prompt"), "（空）"));
    doc.push('\n');

    // ---- 格二：任务与产物 ----
    // 刻意写成"未单列"而不是编一段内容：任务与产物的实际拆分属编排层
    // （方案支柱二 + SOP 那条线），M2 不吞它。留这一格是为了让版本还原不缺项。
    doc.push_str("\n## 任务与产物\n");
    doc.push_str("- 定义层未单列任务清单：本轮运行要做什么由会话提问决定。\n");
    doc.push_str("- 产物契约是运行期入参（`expected_artifacts`），不属于角色定义，故不入本版指纹。\n");

    // ---- 格三：门禁 ----
    doc.push_str("\n## 门禁\n");
    doc.push_str(&format!(
        "- 运行模式：{}（`{}`）\n",
        RunMode::parse(&col("run_mode")).label(),
        RunMode::parse(&col("run_mode")).as_str()
    ));
    doc.push_str(&format!("- 步骤失败时：{}\n", failure_mode_label(&col("plan_auto_approve_mode"))));
    doc.push_str(&format!(
        "- 沙箱：{}；记忆：{}\n",
        if col("allow_sandbox").as_str() == "1" { "开" } else { "关" },
        memory_mode_label(&col("memory_mode"))
    ));

    // ---- 格四：能力引用 ----
    doc.push_str("\n## 能力引用\n");
    doc.push_str(&format!("- 模型：{}\n", model_line(pool, &col("llm_id"), &col("llm_config")).await?));
    let skills = mounted(pool, SKILLS_SQL, agent_id).await?;
    doc.push_str(&format!("- 技能（{}）：{}\n", skills.len(), join_list(&skills)));
    let mcp = mounted(pool, MCP_SQL, agent_id).await?;
    doc.push_str(&format!("- MCP 工具（{}）：{}\n", mcp.len(), join_list(&mcp)));
    let plugins = mounted(pool, PLUGINS_SQL, agent_id).await?;
    doc.push_str(&format!("- 本地插件（{}）：{}\n", plugins.len(), join_list(&plugins)));
    let kbs = mounted(pool, KBS_SQL, agent_id).await?;
    doc.push_str(&format!("- 知识库（{}）：{}\n", kbs.len(), join_list(&kbs)));
    let servers = mounted(pool, SERVERS_SQL, agent_id).await?;
    doc.push_str(&format!("- 服务器（{}）：{}\n", servers.len(), join_list(&servers)));
    let projects = mounted(pool, PROJECTS_SQL, agent_id).await?;
    doc.push_str(&format!(
        "- 授权工程（{}）：{}\n",
        projects.len(),
        join_list(&projects)
    ));
    doc.push_str("  （授权工程是清单，不是本次运行的工作根——后者记在 `agent_run.workspace` / `project_id`。）\n");

    Ok(doc)
}

/// 确保当前定义已落版，返回版本号；未变则复用最新版号，不新增行。
pub async fn ensure_revision(pool: &SqlitePool, agent_id: &str) -> Result<Revision, String> {
    let doc = render(pool, agent_id).await?;
    let digest = digest_of(&doc);
    let latest: Option<(i64, String)> = sqlx::query(
        "SELECT revision, digest FROM agent_definition_revision \
         WHERE agent_id = ? ORDER BY revision DESC LIMIT 1",
    )
    .bind(agent_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| format!("查询角色版本失败：{e}"))?
    .map(|r| (r.try_get::<i64, _>("revision").unwrap_or(0), r.try_get::<String, _>("digest").unwrap_or_default()));

    if let Some((rev, same)) = &latest {
        if same == &digest {
            return Ok(Revision { revision: *rev });
        }
    }
    let next = latest.map(|(rev, _)| rev + 1).unwrap_or(1);
    let now = crate::agent::run::now_ms();
    sqlx::query(
        "INSERT INTO agent_definition_revision \
         (id, agent_id, revision, definition, digest, source, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, 'run', ?, ?)",
    )
    // 主键用 `角色id#版本号`：确定性、天然唯一，省掉再造一个 id 生成器。
    .bind(format!("{agent_id}#{next}"))
    .bind(agent_id)
    .bind(next)
    .bind(&doc)
    .bind(&digest)
    .bind(now)
    .bind(now)
    .execute(pool)
    .await
    .map_err(|e| format!("agent_definition_revision 写入失败：{e}"))?;

    tracing::info!("[agent] definition: 落版 agent_id={agent_id} revision=v{next} digest={digest}");
    Ok(Revision { revision: next })
}

/* ------------------------------------------------------------------ *
 * 取数
 * ------------------------------------------------------------------ */

/// 挂载关系取数。WHERE 条件与 `config_loader` 装配工具面时逐条对齐——
/// 两边条件不一致，文档就会出现"记了却没挂上"或"挂上却没记"的错账。
const SKILLS_SQL: &str =
    "SELECT s.name AS name FROM skill_info s JOIN agent_skill_ref r ON r.skill_id = s.id \
     WHERE r.agent_id = ? ORDER BY s.name";
const MCP_SQL: &str =
    "SELECT COALESCE(NULLIF(m.display_name, ''), NULLIF(m.tool_code, ''), m.id) AS name \
     FROM mcp_tool_definition m JOIN agent_mcp_ref r ON r.tool_id = m.id \
     WHERE r.agent_id = ? ORDER BY name";
const PLUGINS_SQL: &str =
    "SELECT p.name AS name FROM user_plugin_tool p JOIN agent_plugin_ref r ON r.plugin_id = p.id \
     WHERE r.agent_id = ? AND r.is_active = 1 AND p.enabled = 1 ORDER BY p.name";
const KBS_SQL: &str =
    "SELECT k.name AS name FROM knowledge_base k JOIN agent_kb_ref r ON r.kb_id = k.id \
     WHERE r.agent_id = ? ORDER BY r.created_at ASC";
const SERVERS_SQL: &str =
    "SELECT h.name AS name FROM server_host h JOIN agent_server_ref r ON r.server_id = h.id \
     WHERE r.agent_id = ? ORDER BY h.name";
/// 授权工程（M2 新增的 agent_project_ref）——属于"这个角色怎么配的"，故进文档。
const PROJECTS_SQL: &str =
    "SELECT p.name AS name FROM agent_project p JOIN agent_project_ref r ON r.project_id = p.id \
     WHERE r.agent_id = ? ORDER BY p.name";

async fn mounted(pool: &SqlitePool, sql: &str, agent_id: &str) -> Result<Vec<String>, String> {
    let rows = sqlx::query(sql)
        .bind(agent_id)
        .fetch_all(pool)
        .await
        .map_err(|e| format!("查询角色能力引用失败：{e}"))?;
    Ok(rows
        .iter()
        .filter_map(|r| r.try_get::<Option<String>, _>("name").ok().flatten())
        .filter(|s| !s.trim().is_empty())
        .collect())
}

/// 模型行：`名称（model_name）· 私有参数 …`。
/// 私有参数是 `agent_info.llm_config`（`models.config` 的私有副本）——
/// 这一版用的哪套参数，也是"当时怎么配的"的一部分。
async fn model_line(pool: &SqlitePool, llm_id: &str, llm_config: &str) -> Result<String, String> {
    if llm_id.trim().is_empty() {
        return Ok("未指定（走全局默认模型）".to_string());
    }
    let m = sqlx::query("SELECT name, model_name FROM models WHERE id = ?")
        .bind(llm_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| format!("查询模型失败：{e}"))?;
    let label = m.map_or_else(
        || format!("`{llm_id}`（模型记录已删除）"),
        |r| {
            let name: String = r.try_get("name").unwrap_or_default();
            let model_name: String = r.try_get("model_name").unwrap_or_default();
            format!("{name}（`{model_name}`）")
        },
    );
    let cfg = llm_config.trim();
    let params = if cfg.is_empty() || cfg == "{}" || cfg == "null" {
        "沿用模型默认参数".to_string()
    } else {
        format!("私有参数 {cfg}")
    };
    Ok(format!("{label} · {params}"))
}

/* ------------------------------------------------------------------ *
 * 文案
 * ------------------------------------------------------------------ */

fn or_placeholder(v: &str, ph: &str) -> String {
    if v.trim().is_empty() { ph.to_string() } else { v.to_string() }
}

fn join_list(items: &[String]) -> String {
    if items.is_empty() {
        "—".to_string()
    } else {
        items.join("、")
    }
}

/// `plan_auto_approve_mode` 的人读说法。历史值 `sensitive` 与 `always` 行为已一致
/// （M1-3③ 第 2 步删词表后两者不可区分），这里也并入同一句，不做第三套词汇。
fn failure_mode_label(v: &str) -> &'static str {
    match v {
        "never" => "自动接管重试（不弹恢复面板）",
        _ => "停下来问我",
    }
}

fn memory_mode_label(v: &str) -> &'static str {
    match v {
        "active" => "主动召回",
        "forced" => "强制召回",
        _ => "关闭",
    }
}
