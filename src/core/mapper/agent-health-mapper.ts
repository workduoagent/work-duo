/**
 * 活体检查结果（`agent_run_health`，schema v47 / T2）的读侧封装。
 *
 * 分工照 `.workspace/.norms/backend.md`：写入方是引擎
 * （`src-tauri/src/agent/health.rs`，sqlx 直写引擎表），**读侧 SQL 一律在本 mapper**，
 * 组件不得绕过 mapper 直接拼 SQL。
 *
 * 领域模型把落库的两个"区分"如实保留，别合并：
 *  - `exitCode === undefined` = 进程根本没跑成（启动/等待失败）；`exitCode === 1` = 跑了但项目不绿。
 *    这两件事对用户是不同的话，压成同一个 0 就说谎了。
 *  - `timedOut` = 撞超时被 kill，既不等于失败也不等于通过，得单独说。
 */
import { isTauri } from '@/core/config'
import { getDb } from '@/core/db/SqlService'
import { safeParse } from './localFallback'
import type { AgentRunHealthRow } from '@/types/database'

/** 解析出的一处失败位置（文件 / 行 / 消息）。 */
export interface HealthFailure {
  file: string
  line: number
  message: string
}

/** 一条活体检查的执行结果。 */
export interface RunHealthCheck {
  seq: number
  kind: string
  /** 人读名；引擎在声明留空时补 "kind #序号"，所以这里一般都有值。 */
  name?: string
  command: string
  cwd?: string
  /** `undefined` = 进程没跑成（不是"退出码为空"）。 */
  exitCode?: number
  timedOut: boolean
  durationMs?: number
  passed: boolean
  /** 最多 40 条；被上限挤掉的条数写在 `summary` 里，不在这里静默丢。 */
  failures: HealthFailure[]
  summary?: string
}

function rowToCheck(r: AgentRunHealthRow): RunHealthCheck {
  return {
    seq: r.seq,
    kind: r.kind,
    name: r.name ?? undefined,
    command: r.command,
    cwd: r.cwd ?? undefined,
    exitCode: r.exit_code ?? undefined,
    timedOut: r.timed_out === 1,
    durationMs: r.duration_ms ?? undefined,
    passed: r.passed === 1,
    failures: safeParse<HealthFailure[]>(r.failures_json, []),
    summary: r.summary ?? undefined,
  }
}

/** 取某次运行的全部活体检查结果（按声明顺序）。非 Tauri 环境返回空表。 */
export async function listRunHealth(runId: string): Promise<RunHealthCheck[]> {
  if (!isTauri || !runId) return []
  const db = await getDb()
  const rows = await db.select<AgentRunHealthRow[]>(
    'SELECT * FROM agent_run_health WHERE run_id = ? ORDER BY seq ASC',
    [runId],
  )
  return (rows ?? []).map(rowToCheck)
}
