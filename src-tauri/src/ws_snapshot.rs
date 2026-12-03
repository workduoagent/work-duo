//! 工作空间快照与回滚（D' 产物回滚，2026-09-24）。
//!
//! - run 前对工作空间**业务文件**做目录级快照（排除 `.wd_mem` / `.attachments` 等
//!   引擎内部结构——回滚只回滚业务产物，不动记忆与会话轨）；
//! - 快照落 `appDataDir/ws-snapshots/<agentId>/<本地时间戳>/`，每 agent 保留最近
//!   `MAX_SNAPSHOTS_PER_AGENT` 份；
//! - 回滚前自动对当前状态再做一次快照（防误回滚丢当前工作），再清空业务文件并拷回；
//! - 尽力而为：快照失败只告警不阻塞任务（`snapshot_workspace` 由调用方 catch）。

use std::path::{Path, PathBuf};

use tauri::AppHandle;
use tauri::Manager;

const MAX_FILES: usize = 2000;

/// 每个角色保留几份快照。`agent::change` 的整文件恢复要在报「快照已被挤掉」时引用这个数，
/// 所以它是公开口径，不是本模块的私事。
pub const MAX_SNAPSHOTS_PER_AGENT: usize = 5;

/// 快照根目录 `app_data_dir/ws-snapshots`。
///
/// 公开它而不是只暴露 `snapshot_dir`：T3-b 的整文件恢复要在**命令层**拿到这个根
/// （只有 AppHandle 知道 app_data_dir），再把根传进可单测的 `agent::change::restore_file`。
pub fn base_dir(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("app_data_dir 失败：{e}"))?;
    Ok(dir.join("ws-snapshots"))
}

/// 引擎内部结构不进快照（回滚只回滚业务产物）。
fn is_internal(name: &str) -> bool {
    name == ".wd_mem"
        || name == ".attachments"
        || name == ".gitkeep"
        || name == ".pytest_cache"
        || name == "__pycache__"
        || name == "node_modules"
}

fn copy_dir(src: &Path, dst: &Path, counter: &mut usize) -> Result<(), String> {
    std::fs::create_dir_all(dst).map_err(|e| format!("create_dir {} 失败：{e}", dst.display()))?;
    for entry in std::fs::read_dir(src).map_err(|e| format!("read_dir {} 失败：{e}", src.display()))? {
        let entry = entry.map_err(|e| format!("遍历失败：{e}"))?;
        let name = entry.file_name().to_string_lossy().to_string();
        let sp = entry.path();
        let dp = dst.join(&name);
        if sp.is_dir() {
            if is_internal(&name) {
                continue;
            }
            copy_dir(&sp, &dp, counter)?;
        } else {
            *counter += 1;
            if *counter > MAX_FILES {
                return Err(format!("快照文件数超上限 {MAX_FILES}，本次快照中止"));
            }
            std::fs::copy(&sp, &dp).map_err(|e| format!("copy {} 失败：{e}", sp.display()))?;
        }
    }
    Ok(())
}

/// 某角色某时间戳的快照目录（不保证存在，调用方自己判）。
///
/// 目录形状 `app_data_dir/ws-snapshots/<agentId>/<stamp>/` 原本只有本模块知道，
/// T3-b 的「恢复单个文件到运行前」也要按它取原件，所以把它收成一个函数而不是到处拼。
pub fn snapshot_dir(app: &AppHandle, agent_id: &str, stamp: &str) -> Result<PathBuf, String> {
    Ok(base_dir(app)?.join(agent_id).join(stamp))
}

/// run 前快照工作空间业务文件。调用方 catch（失败仅告警不阻塞任务）。
pub fn snapshot_workspace(app: &AppHandle, agent_id: &str, ws: &Path) -> Result<PathBuf, String> {
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S%3f");
    let dst = snapshot_dir(app, agent_id, &stamp.to_string())?;
    let mut counter = 0usize;
    copy_dir(ws, &dst, &mut counter)?;
    prune_old(app, agent_id)?;
    Ok(dst)
}

fn prune_old(app: &AppHandle, agent_id: &str) -> Result<(), String> {
    let agent_dir = base_dir(app)?.join(agent_id);
    if !agent_dir.exists() {
        return Ok(());
    }
    let mut snaps: Vec<PathBuf> = std::fs::read_dir(&agent_dir)
        .map_err(|e| format!("read_dir {} 失败：{e}", agent_dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir())
        .collect();
    snaps.sort();
    while snaps.len() > MAX_SNAPSHOTS_PER_AGENT {
        let oldest = snaps.remove(0);
        let _ = std::fs::remove_dir_all(&oldest);
    }
    Ok(())
}

#[derive(serde::Serialize)]
pub struct SnapshotInfo {
    pub stamp: String,
    pub path: String,
    pub files: usize,
}

/// 列出某 agent 的可用快照（时间升序）。
pub fn list_snapshots(app: &AppHandle, agent_id: &str) -> Result<Vec<SnapshotInfo>, String> {
    let agent_dir = base_dir(app)?.join(agent_id);
    if !agent_dir.exists() {
        return Ok(vec![]);
    }
    let mut out = vec![];
    for entry in std::fs::read_dir(&agent_dir).map_err(|e| format!("read_dir 失败：{e}"))? {
        let entry = entry.map_err(|e| format!("遍历失败：{e}"))?;
        let p = entry.path();
        if !p.is_dir() {
            continue;
        }
        let stamp = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let files = count_files(&p);
        out.push(SnapshotInfo { stamp, path: p.to_string_lossy().to_string(), files });
    }
    out.sort_by(|a, b| a.stamp.cmp(&b.stamp));
    Ok(out)
}

fn count_files(dir: &Path) -> usize {
    let mut n = 0;
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.filter_map(|e| e.ok()) {
            let p = e.path();
            if p.is_dir() {
                n += count_files(&p);
            } else {
                n += 1;
            }
        }
    }
    n
}

/// 快照目录的规模（文件数 + 字节数）。
///
/// T3 把它写进 `agent_run`，是为了让"回退到这次运行之前"的确认框能说清
/// **会覆盖多少东西**——只给一个时间戳，用户无从判断点下去会损失什么。
pub fn snapshot_stats(dir: &Path) -> (u64, u64) {
    let mut files = 0u64;
    let mut bytes = 0u64;
    walk_stats(dir, &mut files, &mut bytes);
    (files, bytes)
}

fn walk_stats(dir: &Path, files: &mut u64, bytes: &mut u64) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.filter_map(|e| e.ok()) {
        let p = e.path();
        if p.is_dir() {
            walk_stats(&p, files, bytes);
        } else {
            *files += 1;
            *bytes += p.metadata().map(|m| m.len()).unwrap_or(0);
        }
    }
}

/// 从 `snapshot_workspace` 返回的目录路径取出时间戳（即目录名）。
pub fn stamp_of(dir: &Path) -> String {
    dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
}

/// 从快照里恢复**单个路径**（T3-b「恢复该文件到运行前」）。
///
/// 与 `rollback_workspace` 的区别就是它能只动一个文件：用户想撤一个文件时，
/// 不该连带丢掉同一轮里别的成果。
///
/// 快照里没有这个路径 ⇒ 本轮开始前它不存在 ⇒ 删掉当前那份，而不是回一句「没得恢复」。
/// 反过来说，这条规则要求调用方先确认这个路径真的在本次运行的改动清单里
/// （见 `agent::change::agent_change_restore_file`），否则就等于一个任意删除入口。
pub fn restore_single(snap_dir: &Path, ws: &Path, target: &Path) -> Result<String, String> {
    let rel = target.strip_prefix(ws).map_err(|_| format!(
        "这个路径不在本次运行的工作区快照覆盖范围内：{}（快照根 {}）",
        target.display(),
        ws.display()
    ))?;
    if rel.as_os_str().is_empty() {
        return Err(
            "目标是工作区根目录本身，逐文件恢复不做整根替换——请用「回退到这次运行之前」。"
                .to_string(),
        );
    }
    let src = snap_dir.join(rel);
    // 落点由快照根重建，不用 target 原串：台账里的路径与这里 canonicalize 出来的
    // 可能一个带 `\\?\` 一个不带，拼在同一棵树上就不会写到真正的文件。
    let dst = ws.join(rel);
    if src.is_dir() {
        // 先清当前那份再拷回，否则本轮往这个目录里新增的子文件会留下来。
        if dst.exists() {
            std::fs::remove_dir_all(&dst)
                .map_err(|e| format!("清理 {} 失败：{e}", dst.display()))?;
        }
        let mut counter = 0usize;
        copy_dir(&src, &dst, &mut counter)?;
        return Ok(format!("已把目录 {} 恢复到运行前（{counter} 个文件）", rel.display()));
    }
    if src.is_file() {
        if dst.is_dir() {
            return Err(format!("{} 在运行前是目录、现在是文件，形态对不上，拒绝覆盖", rel.display()));
        }
        let bytes = std::fs::copy(&src, &dst)
            .map_err(|e| format!("恢复 {} 失败：{e}", dst.display()))?;
        return Ok(format!(
            "已把 {} 恢复到运行前（{bytes} 字节）",
            rel.display()
        ));
    }
    if !dst.exists() {
        return Ok(format!("{} 运行前后都不存在，无需恢复", rel.display()));
    }
    if dst.is_dir() {
        std::fs::remove_dir_all(&dst)
            .map_err(|e| format!("删除 {} 失败：{e}", dst.display()))?;
    } else {
        std::fs::remove_file(&dst)
            .map_err(|e| format!("删除 {} 失败：{e}", dst.display()))?;
    }
    Ok(format!(
        "{} 在本次运行开始前并不存在（是这一轮建出来的），已删除",
        rel.display()
    ))
}

/// 回滚工作空间到指定快照。恢复前自动对当前状态再做一次快照（防误回滚丢当前工作）。
pub fn rollback_workspace(
    app: &AppHandle,
    agent_id: &str,
    ws: &Path,
    stamp: &str,
) -> Result<String, String> {
    let snap_dir = snapshot_dir(app, agent_id, stamp)?;
    if !snap_dir.is_dir() {
        return Err(format!("快照不存在：{stamp}"));
    }
    // 恢复前先快照当前状态（回滚也可撤销）
    let safety = snapshot_workspace(app, agent_id, ws)
        .map_err(|e| format!("回滚前安全快照失败（已中止回滚）：{e}"))?;
    // 清空 ws 内业务条目（保留引擎内部结构）
    for entry in std::fs::read_dir(ws).map_err(|e| format!("read_dir ws 失败：{e}"))? {
        let entry = entry.map_err(|e| format!("遍历失败：{e}"))?;
        let name = entry.file_name().to_string_lossy().to_string();
        if is_internal(&name) {
            continue;
        }
        let p = entry.path();
        let res = if p.is_dir() { std::fs::remove_dir_all(&p) } else { std::fs::remove_file(&p) };
        res.map_err(|e| format!("清理 {} 失败：{e}", p.display()))?;
    }
    // 拷回快照
    let mut counter = 0usize;
    copy_dir(&snap_dir, ws, &mut counter)?;
    Ok(format!(
        "已回滚到快照 {stamp}（恢复 {} 个文件）；回滚前状态已另存快照 {}",
        counter,
        safety.display()
    ))
}

/* ------------------------------------------------------------------ *
 * T3：前端入口（此前只有 MCP 能调，lib.rs 一个命令都没注册）
 * ------------------------------------------------------------------ */

/// 列出某角色可用的工作空间快照（回退确认框用）。
///
/// 走 `spawn_blocking`：列目录+数文件是同步 IO，几千个文件时不该占着异步 worker。
#[tauri::command]
pub async fn ws_snapshot_list(app: AppHandle, agent_id: String) -> Result<Vec<SnapshotInfo>, String> {
    tauri::async_runtime::spawn_blocking(move || list_snapshots(&app, &agent_id))
        .await
        .map_err(|e| format!("读取快照列表失败：{e}"))?
}

/// 回退工作空间到指定快照。
///
/// **必须显式传 workspace**：快照按 `(agent_id, stamp)` 存，而同一角色可能被绑到不同目录。
/// 拿库里的猜测路径去覆盖真实目录，就是把用户没打开的那个仓库刷掉——这个参数不能省。
/// 回退前引擎会先给当前状态另存一份快照（`rollback_workspace` 自带），所以回退本身也可再回退。
#[tauri::command]
pub async fn ws_snapshot_restore(
    app: AppHandle,
    agent_id: String,
    workspace: String,
    stamp: String,
) -> Result<String, String> {
    if workspace.trim().is_empty() || stamp.trim().is_empty() {
        return Err("缺少 workspace 或 stamp，拒绝回退".to_string());
    }
    let ws = std::path::PathBuf::from(workspace);
    if !ws.is_dir() {
        return Err(format!("工作区目录不存在，已中止回退：{}", ws.display()));
    }
    tauri::async_runtime::spawn_blocking(move || rollback_workspace(&app, &agent_id, &ws, &stamp))
        .await
        .map_err(|e| format!("回退任务失败：{e}"))?
}
