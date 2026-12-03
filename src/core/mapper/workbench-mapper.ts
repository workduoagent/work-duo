/**
 * 工作台（控制塔）数据访问层。
 *
 * 职责边界：
 *  - 活跃 run / 门禁挂起 → Rust `workbench_overview` 命令（运行态在内存 registry，
 *    SQLite 不可见），由页面 hook 直接 invoke，不走本文件。
 *  - 本文件只负责 **SQLite 可查** 的部分：今日统计、最近会话、最近事件、活跃小分队。
 *
 * 非浏览器 dev（isTauri=false）下返回空集——控制塔展示空状态，属有意降级。
 */
import { isTauri } from '@/core/config'
import { getDb } from '@/core/db/SqlService'

/** 今日统计（摘要条数据）。 */
export interface TodayStats {
  /** 今日已完成 run 数（agent_run_trace 按本地日终态）。 */
  done: number
  /** 今日失败 run 数（trace 里 error 标记，见 SQL 注释口径）。 */
  failed: number
  /** 今日单智能体轮次（conversation_round 本地日终态）。 */
  rounds: number
  /** 今日小分队轮次。 */
  squadRounds: number
  /** 今日 token 消耗（prompt+completion，单智能体）。 */
  tokens: number
  /** 智能体总数。 */
  agents: number
  /** 小分队总数。 */
  squads: number
}

/** 最近会话（继续工作列表）。 */
export interface RecentSession {
  id: string
  title: string
  agentCode: string
  agentName: string
  status: string
  /** 最后活动时间（epoch ms，end_time ?? start_time ?? created_at）。 */
  lastActiveAt: number
  /** 已有轮次数。 */
  rounds: number
}

/** 最近事件（事件流）。 */
export interface WorkbenchEvent {
  runId: string
  agentId: string
  agentName: string
  /** 终态时间（epoch ms）。 */
  finishedAt: number
  /** 回复摘要（reply 或 thinking 截断，空则给占位）。 */
  summary: string
  promptTokens: number
  completionTokens: number
}

/** 活跃小分队运行。 */
export interface ActiveSquadRun {
  sessionId: string
  squadId: string
  squadName: string
  mode: string
  title: string
  startedAt: number
}

const DAY_START_SQL = `datetime('now','localtime','start of day')`

/** 今日 0 点的本地毫秒时间戳（与 SQL localtime 口径一致的 JS 侧近似）。 */
function todayStartMs(): number {
  const d = new Date()
  d.setHours(0, 0, 0, 0)
  return d.getTime()
}

/** 今日统计。三个查询并行；失败抛出由调用方决定降级。 */
export async function getTodayStats(): Promise<TodayStats> {
  if (!isTauri) return { done: 0, failed: 0, rounds: 0, squadRounds: 0, tokens: 0, agents: 0, squads: 0 }
  const db = await getDb()
  const zero = todayStartMs()
  // run_trace 无 status 列——失败口径：events_json 含 task-error 事件（引擎终态错误必发该事件）
  const traceRows = await db.select<{ done: number; failed: number }[]>(
    `SELECT
       SUM(CASE WHEN events_json NOT LIKE '%"task-error"%' THEN 1 ELSE 0 END) AS done,
       SUM(CASE WHEN events_json LIKE '%"task-error"%' THEN 1 ELSE 0 END) AS failed
     FROM agent_run_trace
     WHERE finished_at >= ${zero}`,
  )
  const roundRows = await db.select<{ rounds: number; tokens: number }[]>(
    `SELECT COUNT(*) AS rounds,
            COALESCE(SUM(COALESCE(input_tokens,0) + COALESCE(output_tokens,0)),0) AS tokens
     FROM agent_conversation_round
     WHERE end_time IS NOT NULL AND datetime(end_time/1000,'unixepoch','localtime') >= ${DAY_START_SQL}`,
  )
  const squadRows = await db.select<{ rounds: number }[]>(
    // 小分队轮次没有"结束"标记（`agent_squad_round` 根本没有 end_time 列，只有 created_at），
    // 所以这里按发生时间数——与上面 agent_conversation_round 按 end_time 数"已结束的轮次"
    // 不是同一个口径，那一列在会话轮次表上真的存在。
    `SELECT COUNT(*) AS rounds
     FROM agent_squad_round
     WHERE datetime(created_at/1000,'unixepoch','localtime') >= ${DAY_START_SQL}`,
  )
  const cntRows = await db.select<{ agents: number; squads: number }[]>(
    `SELECT (SELECT COUNT(*) FROM agent_info) AS agents,
            (SELECT COUNT(*) FROM agent_squad) AS squads`,
  )
  return {
    done: traceRows[0]?.done ?? 0,
    failed: traceRows[0]?.failed ?? 0,
    rounds: roundRows[0]?.rounds ?? 0,
    squadRounds: squadRows[0]?.rounds ?? 0,
    tokens: roundRows[0]?.tokens ?? 0,
    agents: cntRows[0]?.agents ?? 0,
    squads: cntRows[0]?.squads ?? 0,
  }
}

/** 跨智能体的最近会话（继续工作列表；含进行中的，进行中排最前）。 */
export async function getRecentSessions(limit = 6): Promise<RecentSession[]> {
  if (!isTauri) return []
  const db = await getDb()
  const rows = await db.select<
    {
      id: string
      session_name: string | null
      agent_code: string
      agent_name: string | null
      status: string
      last_active: number | null
      rounds: number
    }[]
  >(
    `SELECT s.id, s.session_name, s.agent_code, a.name AS agent_name, s.status,
            COALESCE(s.end_time, s.start_time, s.created_at) AS last_active,
            (SELECT COUNT(*) FROM agent_conversation_round r WHERE r.session_id = s.id) AS rounds
     FROM agent_conversation_session s
     LEFT JOIN agent_info a ON a.identifier = s.agent_code
     ORDER BY CASE WHEN s.status = 'RUNNING' THEN 0 ELSE 1 END, last_active DESC
     LIMIT ?`,
    [limit],
  )
  return rows.map((r) => ({
    id: r.id,
    title: r.session_name || '未命名会话',
    agentCode: r.agent_code,
    agentName: r.agent_name || r.agent_code,
    status: r.status,
    lastActiveAt: r.last_active ?? 0,
    rounds: r.rounds ?? 0,
  }))
}

/** 最近事件（事件流；run 终态归档，含智能体名）。 */
export async function getRecentEvents(limit = 10): Promise<WorkbenchEvent[]> {
  if (!isTauri) return []
  const db = await getDb()
  const rows = await db.select<
    {
      run_id: string
      agent_id: string
      agent_name: string | null
      finished_at: number
      reply: string | null
      thinking: string | null
      prompt_tokens: number | null
      completion_tokens: number | null
    }[]
  >(
    `SELECT t.run_id, t.agent_id, a.name AS agent_name, t.finished_at,
            t.reply, t.thinking, t.prompt_tokens, t.completion_tokens
     FROM agent_run_trace t
     LEFT JOIN agent_info a ON a.id = t.agent_id
     ORDER BY t.finished_at DESC
     LIMIT ?`,
    [limit],
  )
  return rows.map((r) => {
    const raw = (r.reply || r.thinking || '').replace(/\s+/g, ' ').trim()
    return {
      runId: r.run_id,
      agentId: r.agent_id,
      agentName: r.agent_name || r.agent_id,
      finishedAt: r.finished_at,
      summary: raw ? (raw.length > 80 ? raw.slice(0, 80) + '…' : raw) : '任务完成（无文本产出）',
      promptTokens: r.prompt_tokens ?? 0,
      completionTokens: r.completion_tokens ?? 0,
    }
  })
}

/** 活跃小分队运行（status='RUNNING'）。 */
export async function getActiveSquadRuns(): Promise<ActiveSquadRun[]> {
  if (!isTauri) return []
  const db = await getDb()
  const rows = await db.select<
    {
      id: string
      squad_id: string
      squad_name: string | null
      mode: string
      title: string | null
      created_at: number
    }[]
  >(
    `SELECT ss.id, ss.squad_id, q.name AS squad_name, ss.mode, ss.title, ss.created_at
     FROM agent_squad_session ss
     LEFT JOIN agent_squad q ON q.id = ss.squad_id
     WHERE ss.status = 'RUNNING'
     ORDER BY ss.created_at DESC`,
  )
  return rows.map((r) => ({
    sessionId: r.id,
    squadId: r.squad_id,
    squadName: r.squad_name || r.squad_id,
    mode: r.mode,
    title: r.title || '未命名运行',
    startedAt: r.created_at,
  }))
}
