/**
 * 逐块改动台账（`agent_run_change`，schema v49 / T3-b）的读侧封装与撤销入口。
 *
 * 分工照 `.workspace/.norms/backend.md`：写入方是引擎
 * （`src-tauri/src/agent/change.rs`，sqlx 直写引擎表），**读侧 SQL 一律在本 mapper**，
 * 组件不得绕过 mapper 直接拼 SQL。真正改文件的两个动作走 Tauri 命令（要在 Rust 侧
 * 做路径边界与逐行校验，前端拿不到那套 PathGuard）。
 *
 * 这一页要替用户守住的事实：**清单不是全集**。只有声明 `file_mutating` 的工具会落行，
 * zip 解压 / http 存盘 / 产物归档 / 沙箱脚本写文件 / 插件写文件都不在里面
 * （`tool_path` 一次也只解析一个路径参数，move 只记到源端）。缺的那部分由整盘快照兜，
 * 所以组件里的覆盖面提示不是免责声明，是把两档粒度说全。
 */
import { invoke } from '@tauri-apps/api/core'
import { isTauri } from '@/core/config'
import { getDb } from '@/core/db/SqlService'
import { safeParse } from './localFallback'
import type { AgentRunChangeRow } from '@/types/database'

/** 一处连续改动。行内容落库时带换行符（撤销要逐字节还原，CRLF 不能被换成 LF）。 */
export interface ChangeHunk {
  oldStart: number
  old: string[]
  newStart: number
  new: string[]
}

/**
 * `hunks_json` 的整体形状。
 *
 * 键名是 camelCase，与 Rust 侧 `Hunk`/`ChangePayload` 的 `#[serde(rename_all = "camelCase")]`
 * 一一对上——这条由 `runs.test.ts` 从两边源码抠字段名互相对账，不靠人记。
 * 之前 Rust 按默认蛇形输出、TS 按驼峰声明，tsc 一声不响，症状是页面上出现「改前第 NaN 行起」。
 */
export interface ChangePayload {
  created: boolean
  hunks: ChangeHunk[]
}

/** 台账里的一行 = **一次工具调用**对一个文件的改动。 */
export interface RunChange {
  seq: number
  tool: string
  path: string
  op?: string
  /** `undefined` = 内容根本没读到（二进制 / 目录）。显示成「未记录」而不是 0。 */
  added?: number
  removed?: number
  /** `undefined` = 这一处不能按块撤销，原因见 `blocked`。 */
  hunks?: ChangeHunk[]
  /** true = 这个文件是本轮新建的，撤销掉它的块会把文件删掉。 */
  created: boolean
  reverted: boolean
  /** 不能按块撤销时的人读原因；`undefined` = 可以撤销。 */
  blocked?: string
}

/** 去掉行尾换行符再显示——行内容含 `\r\n`，直接渲染会把每一块撑成两倍高。 */
export function hunkLineText(line: string): string {
  return line.replace(/\r?\n$/, '')
}

/** 与 Rust 侧 `agent_change_revert` 的拒绝理由同源于同一批事实，改一处要同时改。 */
function blockedReason(r: AgentRunChangeRow): string | undefined {
  if (r.reverted === 1) return '这一处已经撤销过了'
  if (r.hunks_json) return undefined
  if (r.op === 'move') {
    return '移动/重命名只记到源路径，按块撤销等于把内容复制回来、不是撤销移动——请改用「恢复该文件到运行前」'
  }
  if (r.added === null && r.removed === null) {
    return '改动前后不是 UTF-8 文本（二进制或目录），内容没进台账——请改用「恢复该文件到运行前」'
  }
  return '这个文件单侧超过 4000 行，只算了增删行数没记块——请改用「恢复该文件到运行前」'
}

function rowToChange(r: AgentRunChangeRow): RunChange {
  const parsed = safeParse<Partial<ChangePayload>>(r.hunks_json, {})
  return {
    seq: r.seq,
    tool: r.tool,
    path: r.path,
    op: r.op ?? undefined,
    added: r.added ?? undefined,
    removed: r.removed ?? undefined,
    hunks: r.hunks_json ? (parsed.hunks ?? []) : undefined,
    created: parsed.created === true,
    reverted: r.reverted === 1,
    blocked: blockedReason(r),
  }
}

/** 取某次运行的全部文件改动（按发生顺序）。非 Tauri 环境返回空表。 */
export async function listRunChanges(runId: string): Promise<RunChange[]> {
  if (!isTauri || !runId) return []
  const db = await getDb()
  const rows = await db.select<AgentRunChangeRow[]>(
    'SELECT * FROM agent_run_change WHERE run_id = ? ORDER BY seq ASC',
    [runId],
  )
  return (rows ?? []).map(rowToChange)
}

/** 按文件分组，保持「文件按首次改动排序、块按 seq 排序」。 */
export function groupChangesByFile(changes: RunChange[]): Array<{ path: string; changes: RunChange[] }> {
  const byPath = new Map<string, RunChange[]>()
  for (const c of changes) {
    const list = byPath.get(c.path)
    if (list) list.push(c)
    else byPath.set(c.path, [c])
  }
  return [...byPath.entries()].map(([path, list]) => ({ path, changes: list }))
}

/** 撤销一次工具调用产生的块。返回引擎给的人读结论（含被拒原因）。 */
export async function revertChange(runId: string, seq: number): Promise<string> {
  return invoke<string>('agent_change_revert', { runId, seq })
}

/**
 * 把某个文件恢复到**这次运行开始前**（取 T3-a 绑定的整盘快照里的原件）。
 * 快照里没有这个路径 ⇒ 本轮开始前它不存在 ⇒ 删掉当前那份。
 */
export async function restoreFileToRunStart(runId: string, path: string): Promise<string> {
  return invoke<string>('agent_change_restore_file', { runId, path })
}
