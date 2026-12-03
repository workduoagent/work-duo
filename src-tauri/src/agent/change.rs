//! 运行内逐块改动台账（AgentStudio 升级 T3-b「逐块 diff 与撤销」）。
//!
//! 一句话：把执行器**已经读到内存里**的「改动前 / 改动后」内容留下来，让用户看得见
//! 「这一步到底改了哪几块」，并能撤销其中一块。
//!
//! 补的是 T3-a 留下的粒度缺口：整盘快照是**运行级**还原点，一次运行改坏 2 个文件、
//! 写对 8 个文件时，用户只有「全留」和「全丢」两个选项，只能自己逐文件手工恢复。
//! 这里给的是**块级**——一次工具调用产生的块一起撤销，其它块不动。
//!
//! 五条口径要记住：
//!  1. **不新增一次 diff，也不新增一次读文件**。执行器本来就在 `tool_round.rs` 读
//!     before/after 算增删行数（前端工具行的 +N/-M），算完就扔。本模块只是把同一段
//!     LCS 动态规划的一个副产品（连续改动区间）留下来，所以也**不写第二个 diff 引擎**。
//!  2. **覆盖面天生不全**（方案附录 C.1#2）：只有声明 `file_mutating` 的工具走这条路，
//!     zip 解压/打包、http 下载存盘、产物归档、沙箱脚本写文件、插件写文件都没标注；
//!     `tool_path` 一次也只解析一个路径参数（move 的目标端因此缺失）。
//!     ⇒ 逐块清单不能被读成「这次运行改动的全集」，UI 文案必须把这句写出来；
//!     缺的那部分由 T3-a 的整盘快照兜（`agent_change_restore_file` 就是走快照）。
//!  3. **撤销粒度是「某次工具调用产生的块」**，不是 git 那种任意 hunk 挑选。
//!     因此行漂移保护可以是确定性的，两道守卫：
//!     ① 台账守卫——同一文件在本台账里还有更晚的未撤销改动 ⇒ 拒绝（后面的改动已经把这些
//!        行挪走了，硬套会把它们盖掉）；于是「从最后一次改动往前逐个撤」天然可用。
//!     ② 内容守卫——当前文件对应区段必须与记录的「改后内容」逐行相等 ⇒ 否则拒绝，
//!        挡的是清单之外有人动过这个文件（用户手改、zip/插件写入）。
//!  4. 行切分用 `split_inclusive('\n')` 而**不是** `lines()`：`lines()` 会吞掉 `\r`，
//!     按它重拼等于把整个文件的换行符从 CRLF 刷成 LF——用户看着一行没改，git 看着全篇重写。
//!     带结束符切分对任意内容满足 `s.split_inclusive('\n').concat() == s`，因此逐字节可还原。
//!  5. 「没有这个文件」与「有文件但读不出文本」必须分开（`Snapshot` 三态）。
//!     混成一个 None 的后果不是少显示一行，是**把用户原本存在的二进制文件当成本轮新建删掉**。

use std::path::{Path, PathBuf};

use sqlx::Row;
use tauri::AppHandle;

use crate::agent::events;
use crate::agent::run::now_ms;

/// 单侧超过这个行数就不做逐块 diff。沿用旧 `diff_line_counts` 的规模保护：
/// O(n*m) 的 DP 在这个量级上已经会占着异步 worker 抖一下，逐块化还要多攒一份区间。
const MAX_DIFF_LINES: usize = 4000;
/// `hunks_json` 落库字节上限。一块不舍就得整文件进库，一次全量重写能把一行塞到几 MB；
/// 超了退化成「只有行数、不能按块撤销」，让用户走整文件恢复。
const MAX_HUNKS_JSON_BYTES: usize = 512 * 1024;

/// 一份文件内容的读取结果，三态（见模块注释第 5 条）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Snapshot {
    Text(String),
    /// 路径上什么都没有。
    Absent,
    /// 东西在，但不是 UTF-8 文本（二进制、或 Windows 下读目录）。
    Unreadable,
}

impl Snapshot {
    fn text(&self) -> Option<&str> {
        match self {
            Snapshot::Text(s) => Some(s.as_str()),
            _ => None,
        }
    }
}

/// 读工作文件的文本内容，区分「不存在」与「有但读不出文本」。
///
/// `Err` 的 kind 不止 NotFound：读目录在 Windows 报 PermissionDenied、Unix 报 IsADirectory，
/// 都归 [`Snapshot::Unreadable`]——文件确实在，只是拿不到可比对的原文。
pub fn read_text(path: &Path) -> Snapshot {
    match std::fs::read_to_string(path) {
        Ok(s) => Snapshot::Text(s),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Snapshot::Absent,
        Err(_) => Snapshot::Unreadable,
    }
}

/// 一处连续改动。行内容**含换行符**（模块注释第 4 条）。撤销 = 把 `new` 换回 `old`。
///
/// `rename_all = "camelCase"` 不是风格问题：这份 JSON 会被前端读出来显示行号，
/// 而 TS 侧写的是 `oldStart`——两边键名不一致时 tsc 查不出来（`safeParse` 的返回值是
/// 断言成某个形状的，不是校验出来的），症状是页面上出现「改前第 NaN 行起」。
/// 仓库里凡是过给 TS 的结构都带这个属性（见 `agent/types.rs` 的 `ToolStep`）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Hunk {
    /// 「改动前」文件里的起始行下标（0 起）。
    pub old_start: usize,
    pub old: Vec<String>,
    /// 「改动后」文件里的起始行下标（0 起）——撤销按这个定位。
    pub new_start: usize,
    pub new: Vec<String>,
}

/// 一次工具调用的逐块明细，即 `agent_run_change.hunks_json` 的形状。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangePayload {
    /// true = 改动前这个路径上没有文件（本轮新建）。撤销掉它的块时把文件删掉，
    /// 而不是留一个空壳——空壳会让用户以为文件还在、只是内容没了。
    pub created: bool,
    /// 按 `new_start` 升序，互不重叠（LCS 走链的自然产物）。
    pub hunks: Vec<Hunk>,
}

/// before/after 的比对结论。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffStat {
    /// 前后逐字节相同 ⇒ 这次调用没改动内容，不落台账行。
    NoChange,
    /// 确实动了东西。两个字段都可以是「拿不到」（None），前端据此显示「未做逐块 diff」
    /// 而不是显示 0——0 会被读成「改了但没改行数」。
    Change {
        added: Option<u32>,
        removed: Option<u32>,
        /// Some = 可按块撤销；None = 只记下「这个文件被动过」。
        payload: Option<ChangePayload>,
    },
}

/// 带换行符切行。
fn split_lines(s: &str) -> Vec<&str> {
    s.split_inclusive('\n').collect()
}

/// 用执行器已经在读的这两份内容算逐块 diff（[`diff_snapshots`] 是纯函数，可直接单测）。
pub fn diff_snapshots(before: &Snapshot, after: &Snapshot) -> DiffStat {
    match (before, after) {
        (Snapshot::Text(x), Snapshot::Text(y)) if x == y => return DiffStat::NoChange,
        (Snapshot::Absent, Snapshot::Absent) => return DiffStat::NoChange,
        _ => {}
    }
    // 有一侧读不出文本：原文未知，反推不出安全的块，行数也别编（0 会被读成「没改动」）。
    // 注意两侧都 Unreadable 也要落一行——二进制文件被覆盖是真的发生了，
    // 记成 NoChange 就是让清单漏掉一次真实改动。
    if matches!(before, Snapshot::Unreadable) || matches!(after, Snapshot::Unreadable) {
        return DiffStat::Change {
            added: None,
            removed: None,
            payload: None,
        };
    }
    let b: Vec<&str> = before.text().map(split_lines).unwrap_or_default();
    let a: Vec<&str> = after.text().map(split_lines).unwrap_or_default();
    if b.len() > MAX_DIFF_LINES || a.len() > MAX_DIFF_LINES {
        return DiffStat::Change {
            added: Some(a.len().saturating_sub(b.len()) as u32),
            removed: Some(b.len().saturating_sub(a.len()) as u32),
            payload: None,
        };
    }
    let hunks = lcs_hunks(&b, &a);
    let added = hunks.iter().map(|h| h.new.len() as u32).sum();
    let removed = hunks.iter().map(|h| h.old.len() as u32).sum();
    DiffStat::Change {
        added: Some(added),
        removed: Some(removed),
        payload: Some(ChangePayload {
            created: matches!(before, Snapshot::Absent),
            hunks,
        }),
    }
}

/// 完整 LCS 动态规划 + 正向走链 ⇒ 连续改动块。
///
/// dp 表与旧 `diff_line_counts` 完全同一张：`dp[i][j] = LCS(b[i..], a[j..])`。
/// 差别只在原来只读 `dp[0][0]` 求两个数，现在顺着这张表走一遍链把区间收出来——
/// 所以 `sum(new) / sum(old)` 与旧函数的返回值恒等（有单测钉住）。
fn lcs_hunks(b: &[&str], a: &[&str]) -> Vec<Hunk> {
    let n = b.len();
    let m = a.len();
    let mut dp = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i][j] = if b[i] == a[j] {
                dp[i + 1][j + 1] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }

    let mut hunks: Vec<Hunk> = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < n || j < m {
        if i < n && j < m && b[i] == a[j] {
            i += 1;
            j += 1;
            continue;
        }
        let (old_start, new_start) = (i, j);
        let mut old: Vec<String> = Vec::new();
        let mut new: Vec<String> = Vec::new();
        loop {
            // 又碰上相同行 ⇒ 这一块到此为止，剩下的交给下一轮。
            if i < n && j < m && b[i] == a[j] {
                break;
            }
            if i < n && (j >= m || dp[i + 1][j] >= dp[i][j + 1]) {
                old.push(b[i].to_string());
                i += 1;
            } else if j < m {
                new.push(a[j].to_string());
                j += 1;
            } else {
                break;
            }
        }
        hunks.push(Hunk {
            old_start,
            old,
            new_start,
            new,
        });
    }
    hunks
}

/// 把一块改动的**反向**补丁套到当前文本上（纯函数，撤销的唯一算式）。
///
/// 返回 `Ok(None)` = 撤销后这个文件应当不存在（本轮新建、块又覆盖全文）。
/// 任何一处对不上都返回 `Err` 并说清是第几行——**宁可拒绝到底，也不猜着写用户的文件**。
pub fn apply_reverse(current: &str, payload: &ChangePayload) -> Result<Option<String>, String> {
    let mut cur: Vec<String> = current.split_inclusive('\n').map(str::to_string).collect();
    // 从最后一块往前套：前面的 new_start 不受后面替换影响。
    for h in payload.hunks.iter().rev() {
        let end = h.new_start + h.new.len();
        if end > cur.len() {
            return Err(format!(
                "行号已漂移：要撤销的改动落在第 {}~{} 行，文件现在只有 {} 行",
                h.new_start + 1,
                end,
                cur.len()
            ));
        }
        for (k, want) in h.new.iter().enumerate() {
            if &cur[h.new_start + k] != want {
                return Err(format!(
                    "这份清单之外还有人改过这个文件：第 {} 行已经不是「{}」，按块撤销会连带抹掉那次改动",
                    h.new_start + k + 1,
                    clip_line(want)
                ));
            }
        }
        cur.splice(h.new_start..end, h.old.iter().cloned());
    }
    if payload.created {
        return Ok(None);
    }
    Ok(Some(cur.concat()))
}

/// 报错文本里的单行摘要（去掉换行符，最多 60 字符）。
fn clip_line(s: &str) -> String {
    let one = s.trim_end_matches(['\r', '\n']);
    let mut out: String = one.chars().take(60).collect();
    if one.chars().count() > 60 {
        out.push('…');
    }
    out
}

/// 剥掉 Windows `canonicalize` 带出的 `\\?\` 前缀。
///
/// 为什么存剥过的版本：同一个文件在「改动前已存在」（canonicalize 成功 ⇒ 带前缀）与
/// 「本轮新建」（canonicalize 失败、走逻辑归一化 ⇒ 不带前缀）两种情况下会落成两个不同的
/// 字符串，按文件分组和台账守卫就会认错文件——明明同一个路径却算作两个。
pub(crate) fn strip_verbatim(p: &Path) -> PathBuf {
    if cfg!(windows) {
        let s = p.to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    p.to_path_buf()
}

/* ------------------------------------------------------------------ *
 * 写侧：执行器每改一处落一行
 * ------------------------------------------------------------------ */

/// 执行前抄一份原文（没有目标路径就不抄，返回 None ⇒ `record_after` 什么都不做）。
pub fn read_before(abs: Option<&Path>) -> Option<Snapshot> {
    abs.map(read_text)
}

/// 执行后抄第二份、算 diff、落 `agent_run_change`。
/// 返回给前端工具行用的增删行数（`(None, None)` = 这次连内容都没拿到，别显示 +0/-0）。
///
/// 与 `run::record_snapshot` 同一姿态：**落库失败只 warn，不打断运行**。改动已经写进
/// 用户文件了，台账缺影响的是「能不能按块撤销」，不是「改动有没有发生」；反过来若在这里
/// 抛错，一个库锁就能让整轮运行失败——那是把记账的重要性排到了干活前面。
pub async fn record_after(
    app: &AppHandle,
    tool: &str,
    op: Option<&str>,
    abs: Option<&Path>,
    before: Option<&Snapshot>,
) -> (Option<u32>, Option<u32>) {
    let (Some(abs), Some(before)) = (abs, before) else {
        return (None, None);
    };
    let after = read_text(abs);
    let mut stat = diff_snapshots(before, &after);
    // move 只解析得到源端、目标端没记 ⇒ 反向套块等于「把源路径的内容写回去」，
    // 那是复制而不是撤销移动。退化成只记「这个文件被动过」，撤销交给整文件恢复。
    if op == Some("move") {
        if let DiffStat::Change { payload, .. } = &mut stat {
            *payload = None;
        }
    }
    let (added, removed, payload) = match stat {
        DiffStat::NoChange => return (Some(0), Some(0)),
        DiffStat::Change {
            added,
            removed,
            payload,
        } => (added, removed, payload),
    };
    let run_id = events::current_run_id();
    if run_id.is_empty() {
        return (added, removed); // 自由会话没有 run_id（未建档），不猜归属
    }
    let pool = match crate::agent::engine::round_compactor::get_pool(app).await {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!("[agent] change: 取池失败，本轮逐块台账不落库 run={run_id}：{e}");
            return (added, removed);
        }
    };
    if let Err(e) =
        insert_change(&pool, &run_id, tool, op, abs, added, removed, payload.as_ref()).await
    {
        tracing::warn!("[agent] change: 逐块台账写入失败 run={run_id} tool={tool}：{e}");
    }
    (added, removed)
}

/// 落一行改动台账。**公开是给单测用的**：让测试走真 producer（含 seq 递增与块序列化），
/// 而不是手抄一份 `hunks_json` 去喂撤销——那样 producer 坏了没人知道。
///
/// seq 按 run 递增。工具轮是串行 `for`（`tool_round.rs:213`），同一 run 不会并发写，
/// 所以 MAX+1 够用，不必把计数器一路穿进函数签名。
pub async fn insert_change(
    pool: &sqlx::SqlitePool,
    run_id: &str,
    tool: &str,
    op: Option<&str>,
    abs: &Path,
    added: Option<u32>,
    removed: Option<u32>,
    payload: Option<&ChangePayload>,
) -> Result<(), String> {
    let path = strip_verbatim(abs).to_string_lossy().to_string();
    let hunks_json = match payload {
        Some(p) => {
            let s = serde_json::to_string(p).map_err(|e| format!("序列化逐块明细失败：{e}"))?;
            if s.len() > MAX_HUNKS_JSON_BYTES {
                // 不截断着存：截了套回去就是半个补丁，比不给撤销按钮危险得多。
                tracing::warn!(
                    "[agent] change: 逐块明细 {} 字节超上限，本行只记行数 run={run_id} path={path}",
                    s.len()
                );
                None
            } else {
                Some(s)
            }
        }
        None => None,
    };
    let seq: i64 = sqlx::query(
        "SELECT COALESCE(MAX(seq), 0) + 1 AS seq FROM agent_run_change WHERE run_id = ?",
    )
    .bind(run_id)
    .fetch_one(pool)
    .await
    .map_err(|e| format!("取改动序号失败：{e}"))?
    .try_get("seq")
    .map_err(|e| format!("改动序号类型异常：{e}"))?;
    sqlx::query(
        "INSERT INTO agent_run_change \
         (run_id, seq, tool, path, op, added, removed, hunks_json, reverted, created_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, 0, ?)",
    )
    .bind(run_id)
    .bind(seq)
    .bind(tool)
    .bind(&path)
    .bind(op)
    .bind(added.map(|v| v as i64))
    .bind(removed.map(|v| v as i64))
    .bind(hunks_json.as_deref())
    .bind(now_ms())
    .execute(pool)
    .await
    .map_err(|e| format!("写入 agent_run_change 失败：{e}"))?;
    Ok(())
}

/* ------------------------------------------------------------------ *
 * 撤销（前端入口）
 * ------------------------------------------------------------------ */

/// 撤销一次工具调用产生的全部块。
///
/// 两道守卫的顺序是有意的：先查台账（便宜，且能给出「后面还有哪几步动过这个文件」这种
/// 用户能行动的信息），再读文件做内容守卫。反过来的话，「清单外改过 + 清单内也改过」时
/// 只会报后一种原因，用户以为把引擎的改动撤销掉就行。
#[tauri::command]
pub async fn agent_change_revert(app: AppHandle, run_id: String, seq: i64) -> Result<String, String> {
    let pool = crate::agent::engine::round_compactor::get_pool(&app)
        .await
        .map_err(|e| format!("数据库未就绪：{e}"))?;
    revert_one(&pool, &run_id, seq).await
}

/// 撤销的实际过程。吃 pool 而不是 AppHandle，整条守卫链（台账守卫 + 内容守卫 +
/// `reverted=1` 回写 + 真写文件）才能拿真实 init.sql 建出的库 + 临时目录在单测里跑通——
/// 桌面窗口的按钮我点不到，这段逻辑不该因此就没人验过。
pub async fn revert_one(pool: &sqlx::SqlitePool, run_id: &str, seq: i64) -> Result<String, String> {
    let row = sqlx::query(
        "SELECT tool, path, op, hunks_json, reverted FROM agent_run_change WHERE run_id = ? AND seq = ?",
    )
    .bind(run_id)
    .bind(seq)
    .fetch_optional(pool)
    .await
    .map_err(|e| format!("读取改动记录失败：{e}"))?
    .ok_or_else(|| format!("找不到改动记录（run={run_id} seq={seq}）"))?;

    let tool: String = row.try_get("tool").map_err(|e| e.to_string())?;
    let path: String = row.try_get("path").map_err(|e| e.to_string())?;
    let op: Option<String> = row.try_get("op").map_err(|e| e.to_string())?;
    let hunks_json: Option<String> = row.try_get("hunks_json").map_err(|e| e.to_string())?;
    let reverted: i64 = row.try_get("reverted").map_err(|e| e.to_string())?;

    if reverted == 1 {
        return Err("这一处已经撤销过了——再点一次会把内容往回写第二遍。".to_string());
    }
    let json = hunks_json.ok_or_else(|| match op.as_deref() {
        Some("move") => format!(
            "第 {seq} 处是「{tool}」的移动/重命名：只记了源路径、没记目标端，按块撤销等于把内容复制回来，\
             而不是撤销这次移动。请改用「恢复该文件到运行前」。"
        ),
        Some("delete") => format!(
            "第 {seq} 处删的是二进制文件或目录（{path}），内容没进台账，按块撤销无从下手。\
             请改用「恢复该文件到运行前」。"
        ),
        _ => format!(
            "第 {seq} 处没有逐块记录：改动前后不是 UTF-8 文本，或单侧超过 {MAX_DIFF_LINES} 行只算了行数。\
             请改用「恢复该文件到运行前」。"
        ),
    })?;
    let payload: ChangePayload =
        serde_json::from_str(&json).map_err(|e| format!("台账里的逐块记录读不出来，拒绝撤销：{e}"))?;

    // ① 台账守卫
    let later = sqlx::query(
        "SELECT seq, tool FROM agent_run_change \
         WHERE run_id = ? AND path = ? AND seq > ? AND reverted = 0 ORDER BY seq",
    )
    .bind(run_id)
    .bind(&path)
    .bind(seq)
    .fetch_all(pool)
    .await
    .map_err(|e| format!("查询后续改动失败：{e}"))?;
    if !later.is_empty() {
        let heads: Vec<String> = later
            .iter()
            .take(3)
            .map(|r| {
                let s: i64 = r.try_get("seq").unwrap_or(0);
                let t: String = r.try_get("tool").unwrap_or_default();
                format!("第 {s} 处 {t}")
            })
            .collect();
        return Err(format!(
            "这个文件在这次改动之后还有 {} 处未撤销的改动（{}），行号已经漂移；\
             现在按块撤销会把那些改动一起盖掉。请从最后一处开始逐个撤销，或直接用「恢复该文件到运行前」。",
            later.len(),
            heads.join("、")
        ));
    }

    // ② 内容守卫（清单之外的改动只能靠「逐行对不上」发现）
    match read_text(Path::new(&path)) {
        Snapshot::Text(current) => {
            let reverted_text = apply_reverse(&current, &payload)?;
            let target = PathBuf::from(&path);
            let done = tauri::async_runtime::spawn_blocking(move || match reverted_text {
                Some(text) => std::fs::write(&target, text)
                    .map(|_| {
                        format!(
                            "已把 {} 的第 {seq} 处改动还原",
                            strip_verbatim(&target).display()
                        )
                    })
                    .map_err(|e| format!("写回 {} 失败：{e}", target.display())),
                None => match std::fs::remove_file(&target) {
                    Ok(()) => Ok(format!(
                        "这次改动新建了 {}，已把它删掉（撤销第 {seq} 处）",
                        strip_verbatim(&target).display()
                    )),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(format!(
                        "{} 已经不在了，无需撤销",
                        strip_verbatim(&target).display()
                    )),
                    Err(e) => Err(format!("删除 {} 失败：{e}", target.display())),
                },
            })
            .await
            .map_err(|e| format!("撤销任务失败：{e}"))??;

            // 撤销动作本身也要记账。不记的话第二次点会重复写——而且这一刻内容守卫未必拦得住：
            // 「新建后立刻撤销」这种块，反向补丁又会算出「删掉这个不存在的文件」。
            let marked =
                sqlx::query("UPDATE agent_run_change SET reverted = 1 WHERE run_id = ? AND seq = ?")
                    .bind(run_id)
                    .bind(seq)
                    .execute(pool)
                    .await;
            match marked {
                Ok(r) if r.rows_affected() == 0 => tracing::warn!(
                    "[agent] change: 文件已还原但 reverted 没落上（run={run_id} seq={seq}）"
                ),
                Err(e) => tracing::warn!(
                    "[agent] change: reverted 落库失败 run={run_id} seq={seq}：{e}"
                ),
                _ => {}
            }
            Ok(done)
        }
        Snapshot::Absent => Err(format!(
            "文件已经不在了：{path}。这一处没法再按块撤销（可能被删或被移走），请改用「恢复该文件到运行前」。"
        )),
        Snapshot::Unreadable => Err(format!(
            "{path} 现在不是 UTF-8 文本，逐块比对没有依据，请改用「恢复该文件到运行前」。"
        )),
    }
}

/// 把某个文件恢复到**这次运行开始前**的样子（数据来自 T3-a 绑定的整盘快照）。
///
/// 为什么不走台账的反向补丁：逐块清单天生不全（模块注释第 2 条）。被 zip 解压或插件
/// 写过的文件，台账里根本没有那些块，「撤销所有块」会留下半截状态；而快照抄的是整棵树，
/// 它才知道运行开始前这个文件长什么样——包括「根本没有这个文件」。
#[tauri::command]
pub async fn agent_change_restore_file(
    app: AppHandle,
    run_id: String,
    path: String,
) -> Result<String, String> {
    let pool = crate::agent::engine::round_compactor::get_pool(&app)
        .await
        .map_err(|e| format!("数据库未就绪：{e}"))?;
    // 只有快照根要问 AppHandle（app_data_dir），其余都在 pool + 文件系统上，可单测。
    let root = crate::ws_snapshot::base_dir(&app)?;
    restore_file(&pool, &root, &run_id, &path).await
}

/// 整文件恢复的实际过程。快照根由调用方给：生产传 `app_data_dir/ws-snapshots`，
/// 单测传一个临时目录，这样「快照里没有就删掉」「有就逐字节覆盖」两条规则都真跑得起来。
pub async fn restore_file(
    pool: &sqlx::SqlitePool,
    snapshot_root: &Path,
    run_id: &str,
    path: &str,
) -> Result<String, String> {
    // 只允许恢复台账上真出现过的路径：否则「快照里没有就删掉」这条规则会被拿来删任意文件。
    let seen: i64 =
        sqlx::query("SELECT COUNT(*) AS n FROM agent_run_change WHERE run_id = ? AND path = ?")
            .bind(run_id)
            .bind(path)
            .fetch_one(pool)
            .await
            .map_err(|e| format!("查询改动记录失败：{e}"))?
            .try_get("n")
            .map_err(|e| e.to_string())?;
    if seen == 0 {
        return Err(format!(
            "这次运行（{run_id}）的改动清单里没有 {path}，拒绝动这个文件。\
             整盘还原请用「回退到这次运行之前」。"
        ));
    }

    let run = sqlx::query("SELECT agent_id, workspace, snapshot_stamp FROM agent_run WHERE run_id = ?")
        .bind(run_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| format!("读取运行记录失败：{e}"))?
        .ok_or_else(|| format!("找不到运行记录：{run_id}"))?;
    let agent_id: String = run.try_get("agent_id").map_err(|e| e.to_string())?;
    let workspace: Option<String> = run.try_get("workspace").map_err(|e| e.to_string())?;
    let stamp: Option<String> = run.try_get("snapshot_stamp").map_err(|e| e.to_string())?;

    let workspace = workspace
        .filter(|w| !w.trim().is_empty())
        .ok_or_else(|| format!("这次运行没绑定工作区，取不到运行前原件（run={run_id}）"))?;
    let stamp = stamp.filter(|s| !s.is_empty()).ok_or_else(|| {
        format!(
            "这次运行没有可回退的快照（未绑定工作区、快照失败，或是 v48 之前的老账），\
             只能按块撤销，或用整盘回退。"
        )
    })?;
    let snap_dir = snapshot_root.join(&agent_id).join(&stamp);
    if !snap_dir.is_dir() {
        return Err(format!(
            "快照目录已经不在了（{stamp}）：每个角色只保留最近 {} 份，后来的运行会挤掉它。只能按块撤销。",
            crate::ws_snapshot::MAX_SNAPSHOTS_PER_AGENT
        ));
    }
    // 快照是相对工作区根抄的，所以比的是「各自归一化之后」的两个路径：
    // 台账里存的是 canonicalize 结果（或逻辑归一化），工作区是用户填的原样串，
    // 不先 canonicalize + 剥 `\\?\` 前缀就 strip_prefix 不上。
    let ws = strip_verbatim(
        &std::fs::canonicalize(Path::new(&workspace))
            .map_err(|e| format!("工作区目录解析失败（{workspace}）：{e}"))?,
    );
    let target = strip_verbatim(Path::new(path));

    let msg = tauri::async_runtime::spawn_blocking(move || {
        crate::ws_snapshot::restore_single(&snap_dir, &ws, &target)
    })
    .await
    .map_err(|e| format!("恢复任务失败：{e}"))??;

    let marked = sqlx::query(
        "UPDATE agent_run_change SET reverted = 1 WHERE run_id = ? AND path = ? AND reverted = 0",
    )
    .bind(run_id)
    .bind(path)
    .execute(pool)
    .await;
    let extra = match marked {
        Ok(r) if r.rows_affected() > 0 => format!(
            "；本次运行对该文件的 {} 处改动已一并标记为已撤销",
            r.rows_affected()
        ),
        Ok(_) => String::new(),
        Err(e) => {
            // 文件已经恢复了，这里只能把「台账没更新」说出来——否则用户会再点一次按块撤销。
            tracing::warn!(
                "[agent] change: 整文件恢复后 reverted 没落上 run={run_id} path={path}：{e}"
            );
            "；注意：台账的撤销标记没写进去，别再对同一文件按块撤销。".to_string()
        }
    };
    Ok(format!("{msg}{extra}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(s: &str) -> Snapshot {
        Snapshot::Text(s.to_string())
    }

    /// 旧 `diff_line_counts` 的原样复刻（只到 LCS 长度为止），用来钉住「行数没被逐块化改坏」。
    fn legacy_counts(before: &str, after: &str) -> (u32, u32) {
        let b: Vec<&str> = before.lines().collect();
        let a: Vec<&str> = after.lines().collect();
        if b.is_empty() && a.is_empty() {
            return (0, 0);
        }
        let (n, m) = (b.len(), a.len());
        let mut dp = vec![vec![0u32; m + 1]; n + 1];
        for i in (0..n).rev() {
            for j in (0..m).rev() {
                dp[i][j] = if b[i] == a[j] {
                    dp[i + 1][j + 1] + 1
                } else {
                    dp[i + 1][j].max(dp[i][j + 1])
                };
            }
        }
        let lcs = dp[0][0];
        ((m as u32).saturating_sub(lcs), (n as u32).saturating_sub(lcs))
    }

    fn counts(before: &str, after: &str) -> (u32, u32) {
        match diff_snapshots(&t(before), &t(after)) {
            DiffStat::Change {
                added: Some(a),
                removed: Some(r),
                ..
            } => (a, r),
            other => panic!("期望拿到行数，实际 {other:?}"),
        }
    }

    fn payload(before: &str, after: &str) -> ChangePayload {
        match diff_snapshots(&t(before), &t(after)) {
            DiffStat::Change {
                payload: Some(p), ..
            } => p,
            other => panic!("期望逐块明细，实际 {other:?}"),
        }
    }

    #[test]
    fn hunk_sums_match_the_legacy_line_counts() {
        let cases = [
            ("a\nb\nc\n", "a\nB\nc\n"),
            ("", "x\n"),
            ("one\n", ""),
            ("a\nb\nc\n", "c\nb\na\n"),
            ("1\n2\n3\n4\n5\n", "1\n3\n5\n"),
            ("1\n2\n3\n4\n5\n", "1\n2\nx\ny\nz\n5\n"),
            ("同一\n中文\n行\n", "同一\n改动\n行\n尾\n"),
        ];
        for (b, a) in cases {
            assert_eq!(counts(b, a), legacy_counts(b, a), "before={b:?} after={a:?}");
        }
    }

    #[test]
    fn reverting_a_block_restores_bytes_exactly() {
        let before = "行一\n行二\n行三\n";
        let after = "行一\n改过的行二\n行三\n";
        let p = payload(before, after);
        assert_eq!(p.hunks.len(), 1);
        assert_eq!(apply_reverse(after, &p).unwrap(), Some(before.to_string()));
    }

    #[test]
    fn crlf_survives_a_revert() {
        // 这条钉的是模块注释第 4 条：用 lines() 切会把整个文件的换行符刷掉。
        let before = "a\r\nb\r\nc\r\n";
        let after = "a\r\nB\r\nc\r\n";
        let p = payload(before, after);
        assert_eq!(apply_reverse(after, &p).unwrap(), Some(before.to_string()));
    }

    #[test]
    fn missing_trailing_newline_round_trips() {
        let before = "a\nb";
        let after = "a\nb\nc";
        let p = payload(before, after);
        assert_eq!(apply_reverse(after, &p).unwrap(), Some(before.to_string()));
    }

    #[test]
    fn a_created_file_is_deleted_rather_than_emptied() {
        let p = payload("", "新建的一行\n");
        // before 传空串等于"文件在、内容是空"，上面那例不该标 created；换个真 Absent 的：
        assert!(!p.created);
        let p2 = match diff_snapshots(&Snapshot::Absent, &t("新建的一行\n")) {
            DiffStat::Change { payload: Some(p), .. } => p,
            other => panic!("{other:?}"),
        };
        assert!(p2.created);
        assert_eq!(apply_reverse("新建的一行\n", &p2).unwrap(), None);
    }

    #[test]
    fn reverting_a_deletion_writes_the_content_back() {
        let original = "留档\n内容\n";
        let p = match diff_snapshots(&t(original), &Snapshot::Absent) {
            DiffStat::Change { payload: Some(p), .. } => p,
            other => panic!("{other:?}"),
        };
        assert!(!p.created);
        assert_eq!(p.hunks[0].new, Vec::<String>::new());
        assert_eq!(apply_reverse("", &p).unwrap(), Some(original.to_string()));
    }

    #[test]
    fn scattered_edits_split_into_separate_hunks() {
        let before = "1\n2\n3\n4\n5\n6\n7\n8\n";
        let after = "1\nx\n3\n4\n5\ny\n7\n8\n";
        let p = payload(before, after);
        assert_eq!(p.hunks.len(), 2, "两处不连续的改动应是两块：{:?}", p.hunks);
        assert_eq!(apply_reverse(after, &p).unwrap(), Some(before.to_string()));
    }

    #[test]
    fn reverting_the_last_block_leaves_the_earlier_one() {
        // 这是 T3-b 相对 T3-a 的唯一增量：整盘快照只有"全退"，这里要能只退后一步。
        let v0 = "a\nb\nc\n";
        let v1 = "a\nB\nc\n"; // 第 1 处改动
        let v2 = "a\nB\nc\nd\n"; // 第 2 处改动
        let p1 = payload(v0, v1);
        let p2 = payload(v1, v2);
        let back2 = apply_reverse(v2, &p2).unwrap().unwrap();
        assert_eq!(back2, v1.to_string(), "只退第 2 处：第 1 处的 B 必须留着");
        assert_ne!(back2, v0.to_string());
        // 再退第 1 处才回到原文
        assert_eq!(apply_reverse(&back2, &p1).unwrap(), Some(v0.to_string()));
    }

    #[test]
    fn drifted_content_is_refused_instead_of_guessed() {
        let after = "a\nB\nc\n";
        let p = payload("a\nb\nc\n", after);
        // 用户在引擎之外把 B 又改成别的
        let drifted = "a\nZ\n";
        let err = apply_reverse(drifted, &p).unwrap_err();
        assert!(err.contains("行号已漂移") || err.contains("还有人改过"), "{err}");
    }

    #[test]
    fn identical_content_records_nothing() {
        assert_eq!(diff_snapshots(&t("a\n"), &t("a\n")), DiffStat::NoChange);
        assert_eq!(diff_snapshots(&Snapshot::Absent, &Snapshot::Absent), DiffStat::NoChange);
    }

    #[test]
    fn a_binary_overwrite_stays_listed_without_hunks() {
        // 两侧都读不出文本：改动确实发生了，记成 NoChange 就是让清单漏一次真实改动。
        let s = diff_snapshots(&Snapshot::Unreadable, &Snapshot::Unreadable);
        match s {
            DiffStat::Change { added, removed, payload } => {
                assert_eq!(added, None);
                assert_eq!(removed, None);
                assert!(payload.is_none());
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn oversized_files_get_counts_only() {
        let before: String = (0..MAX_DIFF_LINES + 1).map(|i| format!("行{i}\n")).collect();
        let after = format!("{before}多出来的一行\n");
        match diff_snapshots(&t(&before), &t(&after)) {
            DiffStat::Change { added, removed, payload } => {
                assert_eq!((added, removed), (Some(1), Some(0)));
                assert!(payload.is_none(), "超限必须退化成只能整文件恢复");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn stored_hunks_round_trip_through_json() {
        let p = payload("a\nb\nc\n", "a\nB\nc\nd\n");
        let json = serde_json::to_string(&p).unwrap();
        let back: ChangePayload = serde_json::from_str(&json).unwrap();
        assert_eq!(back, p);
        assert_eq!(apply_reverse("a\nB\nc\nd\n", &back).unwrap(), Some("a\nb\nc\n".to_string()));
    }

    /* ---------------- 撤销整链：真 init.sql 建的库 + 真临时目录 ----------------
     *
     * 为什么要整链测：桌面窗口的按钮我点不到，而「能不能只撤一块」这件事的正确性
     * 全在两道守卫与 `reverted` 回写的配合上。只单测 `apply_reverse` 的话，
     * 守卫写反一个条件（比如漏掉 `reverted = 0`），真机上就是
     * 「撤销一次没反应、再点把文件写坏」——而那正是这轮要交付的动作本身。
     */

    /// 测试库直接吃**真实的 init.sql**（与 `agent/run.rs` 的测试同一手法）：
    /// 引擎写侧的列名与前端 DDL 漂移时，SQL 是字符串，cargo 查不出来，这里能。
    const INIT_SQL: &str = include_str!("../../../src/assets/sql/init.sql");

    async fn real_pool() -> sqlx::SqlitePool {
        use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
        use std::str::FromStr;
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(SqliteConnectOptions::from_str("sqlite::memory:").unwrap())
            .await
            .unwrap();
        let mut failures = Vec::new();
        for stmt in INIT_SQL.split(';') {
            let s = stmt.trim();
            if s.is_empty()
                || s.lines()
                    .all(|l| l.trim().is_empty() || l.trim_start().starts_with("--"))
            {
                continue;
            }
            if let Err(e) = sqlx::query(s).execute(&pool).await {
                failures.push(format!("{}｜{}", e, s.chars().take(60).collect::<String>()));
            }
        }
        assert!(failures.is_empty(), "init.sql 有语句在 SQLite 上执行失败：{failures:#?}");
        pool
    }

    /// 临时目录用完就删。`Deref` 到 `PathBuf` 是为了调用点不用改；`Drop` 是为了
    /// 断言失败沿 unwind 退出时也照删——测试不该在用户的 `%TEMP%` 里留东西，
    /// 而固定 tag 名只是把泄漏从"每次跑加一批"压成"永远这一批"，不算清干净。
    struct Tmp(PathBuf);
    impl std::ops::Deref for Tmp {
        type Target = PathBuf;
        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp_dir(tag: &str) -> Tmp {
        let mut p = std::env::temp_dir();
        p.push(format!("workduo-t3b-{tag}"));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Tmp(p)
    }

    /// 生产环境里 `abs` 来自 `PathGuard`（canonicalize 过），测试照同一形状归一化：
    /// Windows 的 `temp_dir()` 给的是 8.3 短名，不展开的话台账 key 与快照比对就对不上。
    fn abs_of(dir: &Path, name: &str) -> PathBuf {
        let root = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        strip_verbatim(&root).join(name)
    }

    fn s(p: &Path) -> String {
        p.to_string_lossy().to_string()
    }

    async fn seed_run(pool: &sqlx::SqlitePool, run_id: &str, ws: &Path, stamp: &str) {
        sqlx::query(
            "INSERT INTO agent_run (run_id, agent_id, status, started_at, created_at, workspace, snapshot_stamp) \
             VALUES (?, 'agt-1','succeeded',1,1,?,?)",
        )
        .bind(run_id)
        .bind(s(ws))
        .bind(stamp)
        .execute(pool)
        .await
        .unwrap();
    }

    /// 用**真 producer** 落一行：diff、seq 递增、JSON 序列化都算在内。
    /// 手抄一份 `hunks_json` 去喂撤销的话，producer 坏了没人知道。
    async fn record(
        pool: &sqlx::SqlitePool,
        run_id: &str,
        tool: &str,
        op: &str,
        file: &Path,
        before: Snapshot,
        after: Snapshot,
    ) {
        let stat = diff_snapshots(&before, &after);
        let DiffStat::Change {
            added,
            removed,
            payload,
        } = stat
        else {
            panic!("用例需要一行改动，diff 却判成 {stat:?}");
        };
        insert_change(
            pool,
            run_id,
            tool,
            Some(op),
            file,
            added,
            removed,
            payload.as_ref(),
        )
        .await
        .unwrap();
    }

    async fn reverted_of(pool: &sqlx::SqlitePool, run_id: &str, seq: i64) -> i64 {
        sqlx::query("SELECT reverted FROM agent_run_change WHERE run_id = ? AND seq = ?")
            .bind(run_id)
            .bind(seq)
            .fetch_one(pool)
            .await
            .unwrap()
            .try_get::<i64, _>("reverted")
            .unwrap()
    }

    /// 键名钉死：前端按 `oldStart` 读行号，这里输出成 `old_start` 页面就显示「第 NaN 行」。
    /// 另一头由 `src/pages/agent-studio/runs.test.ts` 从源码抠字段名与 TS 接口比对，两边都不只手抄。
    #[test]
    fn hunks_json_uses_camel_case_keys_for_the_frontend() {
        let p = payload("a
b
c
", "a
B
c
d
");
        let v: serde_json::Value = serde_json::to_value(&p).unwrap();
        assert_eq!(v["created"], serde_json::json!(false));
        assert!(v["hunks"].is_array(), "{v}");
        let h = &v["hunks"][0];
        for k in ["oldStart", "old", "newStart", "new"] {
            assert!(h.get(k).is_some(), "hunks_json 缺键 {k}，前端读出来是 undefined：{h}");
        }
        assert!(
            h.get("old_start").is_none(),
            "别再输出蛇形键：TS 按 oldStart 读，行号会变成 NaN"
        );
    }

    #[tokio::test]
    async fn revert_undoes_the_last_change_and_keeps_the_earlier_one() {
        let pool = real_pool().await;
        let ws = temp_dir("order");
        seed_run(&pool, "r-1", &ws, "STAMP").await;
        let a = abs_of(&ws, "a.txt");

        let v0 = "one\ntwo\nthree\n";
        let v1 = "one\nTWO\nthree\n";
        let v2 = "one\nTWO\nthree\nfour\n";
        std::fs::write(&a, v0).unwrap();
        record(
            &pool,
            "r-1",
            "native__edit_file",
            "edit",
            &a,
            Snapshot::Text(v0.into()),
            Snapshot::Text(v1.into()),
        )
        .await;
        record(
            &pool,
            "r-1",
            "native__write_file",
            "write",
            &a,
            Snapshot::Text(v1.into()),
            Snapshot::Text(v2.into()),
        )
        .await;
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM agent_run_change WHERE run_id='r-1'")
                .fetch_one(&pool)
                .await
                .unwrap(),
            2,
            "两次调用应各落一行"
        );
        std::fs::write(&a, v2).unwrap();

        // 先撤第 1 处必须被拒：第 2 处还压在它上面，行号已经漂移
        let err = revert_one(&pool, "r-1", 1).await.unwrap_err();
        assert!(err.contains("还有 1 处未撤销"), "拒绝理由要点名压着的是谁：{err}");
        assert_eq!(reverted_of(&pool, "r-1", 1).await, 0, "被拒不等于做了");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), v2, "被拒时一个字节都不该动");

        // 从后往前撤：第 2 处退掉，第 1 处的改动必须留着——这就是整盘快照给不出的判据
        let msg = revert_one(&pool, "r-1", 2).await.unwrap();
        assert!(msg.contains("还原"), "{msg}");
        let after2 = std::fs::read_to_string(&a).unwrap();
        assert_eq!(after2, v1, "只该退第 2 处");
        assert_ne!(after2, v0, "连第 1 处一起退掉就是整文件回滚，不是按块撤销");
        assert_eq!(reverted_of(&pool, "r-1", 2).await, 1);
        assert_eq!(reverted_of(&pool, "r-1", 1).await, 0);

        // 再退第 1 处才回到原文
        revert_one(&pool, "r-1", 1).await.unwrap();
        assert_eq!(std::fs::read_to_string(&a).unwrap(), v0);

        // 第三次点同一处：靠 `reverted` 记账拦住，而不是赌内容守卫刚好对不上
        let err = revert_one(&pool, "r-1", 1).await.unwrap_err();
        assert!(err.contains("已经撤销过"), "{err}");
    }

    #[tokio::test]
    async fn revert_refuses_when_the_file_changed_outside_the_ledger() {
        let pool = real_pool().await;
        let ws = temp_dir("drift");
        seed_run(&pool, "r-1", &ws, "STAMP").await;
        let a = abs_of(&ws, "a.txt");
        std::fs::write(&a, "a\nb\nc\n").unwrap();
        record(
            &pool,
            "r-1",
            "native__edit_file",
            "edit",
            &a,
            Snapshot::Text("a\nb\nc\n".into()),
            Snapshot::Text("a\nB\nc\n".into()),
        )
        .await;
        // 台账之外有人把 B 换掉了（用户手改、或 zip/插件写入）——逐块清单看不见那次
        std::fs::write(&a, "a\nZ\n").unwrap();

        let err = revert_one(&pool, "r-1", 1).await.unwrap_err();
        assert!(err.contains("还有人改过"), "内容守卫没兜住清单外的改动：{err}");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "a\nZ\n", "拒绝时不能留下半截写入");
        assert_eq!(reverted_of(&pool, "r-1", 1).await, 0);
    }

    #[tokio::test]
    async fn revert_removes_a_file_the_run_created() {
        let pool = real_pool().await;
        let ws = temp_dir("created");
        seed_run(&pool, "r-1", &ws, "STAMP").await;
        let a = abs_of(&ws, "new.txt");
        record(
            &pool,
            "r-1",
            "native__write_file",
            "write",
            &a,
            Snapshot::Absent,
            Snapshot::Text("新建的一行\n".into()),
        )
        .await;
        std::fs::write(&a, "新建的一行\n").unwrap();

        let msg = revert_one(&pool, "r-1", 1).await.unwrap();
        assert!(msg.contains("删掉"), "{msg}");
        assert!(!a.exists(), "本轮新建的文件撤销后要真的消失——留个空壳是骗人");
    }

    #[tokio::test]
    async fn a_row_without_hunks_is_refused_with_its_own_reason() {
        let pool = real_pool().await;
        let ws = temp_dir("move");
        seed_run(&pool, "r-1", &ws, "STAMP").await;
        let a = abs_of(&ws, "old.txt");
        std::fs::write(&a, "内容\n").unwrap();
        // move 的降级形状：有行数、没块（`record_after` 里把 payload 丢了）
        insert_change(&pool, "r-1", "native__move_path", Some("move"), &a, Some(0), Some(1), None)
            .await
            .unwrap();

        let err = revert_one(&pool, "r-1", 1).await.unwrap_err();
        assert!(err.contains("移动/重命名"), "{err}");
        assert!(std::fs::read_to_string(&a).unwrap() == "内容\n", "拒绝时不该动文件");
    }

    #[tokio::test]
    async fn restore_file_takes_the_original_from_the_snapshot() {
        let pool = real_pool().await;
        let ws = temp_dir("restore");
        let root = temp_dir("restore-snap");
        let stamp = "20261203-000000000";
        let snap = root.join("agt-1").join(stamp);
        std::fs::create_dir_all(&snap).unwrap();
        // 快照里躺着运行前的原件（CRLF，验逐字节而不是逐行近似）
        std::fs::write(snap.join("a.txt"), "运行前\r\n第二行\r\n").unwrap();
        seed_run(&pool, "r-9", &ws, stamp).await;

        let a = abs_of(&ws, "a.txt");
        let b = abs_of(&ws, "b.txt");
        std::fs::write(&a, "运行后被改坏\r\n").unwrap();
        std::fs::write(&b, "本轮新建\r\n").unwrap();
        record(
            &pool,
            "r-9",
            "native__edit_file",
            "edit",
            &a,
            Snapshot::Text("运行前\r\n第二行\r\n".into()),
            Snapshot::Text("运行后被改坏\r\n".into()),
        )
        .await;
        record(
            &pool,
            "r-9",
            "native__write_file",
            "write",
            &b,
            Snapshot::Absent,
            Snapshot::Text("本轮新建\r\n".into()),
        )
        .await;

        // ① 快照里有 ⇒ 逐字节退回原件
        let msg = restore_file(&pool, &root, "r-9", &s(&a)).await.unwrap();
        assert!(msg.contains("a.txt"), "{msg}");
        assert_eq!(std::fs::read(&a).unwrap(), "运行前\r\n第二行\r\n".as_bytes());

        // ② 快照里没有 ⇒ 本轮开始前它不存在 ⇒ 删掉
        let msg = restore_file(&pool, &root, "r-9", &s(&b)).await.unwrap();
        assert!(msg.contains("并不存在"), "{msg}");
        assert!(!b.exists());

        // ③ 两处都标记为已撤销，否则再点按块撤销会拿旧块写文件
        assert_eq!(reverted_of(&pool, "r-9", 1).await, 1);
        assert_eq!(reverted_of(&pool, "r-9", 2).await, 1);
    }

    #[tokio::test]
    async fn restore_refuses_a_path_that_is_not_in_the_ledger() {
        let pool = real_pool().await;
        let ws = temp_dir("untracked");
        let root = temp_dir("untracked-snap");
        std::fs::create_dir_all(root.join("agt-1").join("STAMP")).unwrap();
        seed_run(&pool, "r-1", &ws, "STAMP").await;
        let other = abs_of(&ws, "untouched.txt");
        std::fs::write(&other, "别碰我\n").unwrap();

        let err = restore_file(&pool, &root, "r-1", &s(&other)).await.unwrap_err();
        assert!(err.contains("改动清单里没有"), "{err}");
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "别碰我\n");
    }

    #[tokio::test]
    async fn seq_increments_per_run_so_path_grouping_is_stable() {
        let pool = real_pool().await;
        let ws = temp_dir("seq");
        seed_run(&pool, "r-a", &ws, "STAMP").await;
        seed_run(&pool, "r-b", &ws, "STAMP").await;
        let a = abs_of(&ws, "a.txt");
        let b = abs_of(&ws, "b.txt");
        std::fs::write(&a, "x\n").unwrap();
        std::fs::write(&b, "x\n").unwrap();
        for run in ["r-a", "r-b"] {
            for f in [&a, &b] {
                record(
                    &pool,
                    run,
                    "native__edit_file",
                    "edit",
                    f,
                    Snapshot::Text("x\n".into()),
                    Snapshot::Text("y\n".into()),
                )
                .await;
            }
        }
        let seqs: Vec<(String, i64)> = sqlx::query("SELECT run_id, seq FROM agent_run_change ORDER BY run_id, seq")
            .fetch_all(&pool)
            .await
            .unwrap()
            .iter()
            .map(|r| {
                (
                    r.try_get::<String, _>("run_id").unwrap(),
                    r.try_get::<i64, _>("seq").unwrap(),
                )
            })
            .collect();
        assert_eq!(
            seqs,
            vec![
                ("r-a".to_string(), 1),
                ("r-a".to_string(), 2),
                ("r-b".to_string(), 1),
                ("r-b".to_string(), 2),
            ],
            "seq 必须按 run 各自递增：跨 run 共用会让台账守卫把别人的改动当成后续改动"
        );
    }
}
