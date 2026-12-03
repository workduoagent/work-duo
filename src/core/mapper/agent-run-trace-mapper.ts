/**
 * 运行（run）数据访问层（mapper）。
 *
 * 两张表、两个职责（写入方都在 Rust 引擎侧，本文件只读）：
 *  - `agent_run`（DDL v42）——**一次运行的身份与状态机**：起播即建档，全程 UPDATE。
 *    运行列表 / 成本归因 / 中断识别都读这张。状态与终态原因见 `@/types/database`。
 *  - `agent_run_trace`（DDL v32）——run 终态时的全量事件流归档，供「历史轨迹回放」。
 *
 * 为什么分两张：trace 只在终态写，卡住/崩溃的运行压根没有 trace 行——
 * 这正是 v42 之前「昨天那次卡在哪一步」无法回答的原因（身份无处挂账）。
 * 因此 `tracePersisted=false` 且已终态，读出来就是「崩了没留轨迹」，
 * 界面应显式说"无轨迹"，而不是显示一个空白回放页。
 */
import { isTauri } from '@/core/config'
import { getDb } from '@/core/db/SqlService'
import { invoke } from '@tauri-apps/api/core'
import type { AgentRunEndedReason, AgentRunRow, AgentRunStatus } from '@/types/database'

/**
 * 一次运行（领域模型，camelCase）。
 * 刻意不叫 `RunDetail`：列表与详情共用同一行形状（列表点进去就是详情抽屉），
 * 分成两个类型只会让"列表有的字段详情没有"这类问题悄悄出现。
 */
export interface RunItem {
  runId: string
  agentId: string
  agentName?: string
  sessionId?: string
  roundId?: string
  workspace?: string
  /** 本次绑定（M2）：工程 id 与名字。名字是 LEFT JOIN 出来的——工程记录可能已被删。 */
  projectId?: string
  projectName?: string
  llmModel?: string
  status: AgentRunStatus
  endedReason?: AgentRunEndedReason
  error?: string
  startedAt: number
  finishedAt?: number
  promptTokens: number
  completionTokens: number
  /** 事件流是否已归档进 agent_run_trace。 */
  tracePersisted: boolean
  /**
   * v48（T3）：这次运行开头那份工作空间快照。`snapshotStamp` 为空 = 没有可回退的快照
   * （未绑定工作区、快照失败、或升级前的老账）——UI 要显示"无快照"而不是一个灰按钮。
   */
  snapshotStamp?: string
  snapshotFiles?: number
  snapshotBytes?: number
  /** v51（T5-c）：这次运行是接着哪一次跑的（续跑行才有）。 */
  resumedFrom?: string
  /** 墙钟耗时（未结束的运行按当前时刻计，用于「跑了多久还卡着」判断）。 */
  wallMs: number
}

/**
 * 一次中断运行的可续性判定（Rust `commands::RunResumeCheck` 的镜像）。
 *
 * 判据只在后端一处（`prepare_resume`）：前端不许自己按 status==='blocked' 猜"应该能续"——
 * 那会造成"按钮给了、点了报错"与"其实能续却没按钮"两种错法。
 */
export interface RunResumeCheck {
  runId: string
  resumable: boolean
  /** 不可续的原因码，与 Rust `commands::resume_block` 同源。 */
  blockedBy?: ResumeBlockedBy
  /** 后端已经写好的人读原因（界面直接显示，不再拼一遍）。 */
  blockedDetail?: string
  status: string
  endedReason?: string
  totalSteps: number
  doneSteps: number
  pendingTitles: string[]
  /** 已经接过这条运行的新 run_id（already_resumed 时给出）。 */
  resumedBy?: string
}

/** 不可续原因码（与 Rust `commands::resume_block::ALL` 同源，漏配由 runs.test.ts 挡）。 */
export type ResumeBlockedBy =
  | 'no_run'
  | 'no_agent'
  | 'not_interrupted'
  | 'still_active'
  | 'no_session'
  | 'no_workspace'
  | 'no_graph'
  | 'no_plan'
  | 'already_done'
  | 'already_resumed'

/** 一次运行钉住的资产。 */
export interface RunAssetPin {
  kind: string
  refId: string
  refName?: string
  digest?: string
}

function runFromRow(r: RunRowWithProject): RunItem {
  const end = r.finished_at ?? Date.now()
  return {
    runId: r.run_id,
    agentId: r.agent_id,
    agentName: r.agent_name ?? undefined,
    sessionId: r.session_id ?? undefined,
    roundId: r.round_id ?? undefined,
    workspace: r.workspace ?? undefined,
    projectId: r.project_id ?? undefined,
    projectName: r.project_name ?? undefined,
    llmModel: r.llm_model ?? undefined,
    status: r.status,
    endedReason: r.ended_reason ?? undefined,
    error: r.error ?? undefined,
    startedAt: r.started_at,
    finishedAt: r.finished_at ?? undefined,
    promptTokens: r.prompt_tokens,
    completionTokens: r.completion_tokens,
    tracePersisted: r.trace_persisted === 1,
    snapshotStamp: r.snapshot_stamp ?? undefined,
    snapshotFiles: r.snapshot_files ?? undefined,
    snapshotBytes: r.snapshot_bytes ?? undefined,
    resumedFrom: r.resumed_from ?? undefined,
    wallMs: Math.max(0, end - r.started_at),
  }
}

/**
 * 查询行 = 表行 + LEFT JOIN 带出的工程名。
 * 单独拼类型而不是往 `AgentRunRow` 里塞 `project_name`：那个接口是 agent_run 的**表列**镜像，
 * 混进连接产物会让"这列到底存不存在于表里"重新变成猜谜。
 */
type RunRowWithProject = AgentRunRow & { project_name?: string | null }

/** 运行列表：按智能体/会话/状态过滤，started_at 倒序，默认最近 50 条。 */
export async function listRuns(
  filter: { agentId?: string; sessionId?: string; status?: AgentRunStatus; limit?: number } = {},
): Promise<RunItem[]> {
  if (!isTauri) return []
  const limit = Math.min(Math.max(filter.limit ?? 50, 1), 200)
  const conditions: string[] = []
  const params: unknown[] = []
  if (filter.agentId) {
    conditions.push('r.agent_id = ?')
    params.push(filter.agentId)
  }
  if (filter.sessionId) {
    conditions.push('r.session_id = ?')
    params.push(filter.sessionId)
  }
  if (filter.status) {
    conditions.push('r.status = ?')
    params.push(filter.status)
  }
  const where = conditions.length ? `WHERE ${conditions.join(' AND ')}` : ''
  const db = await getDb()
  const rows = await db.select<RunRowWithProject[]>(
    `SELECT r.*, p.name AS project_name
     FROM agent_run r LEFT JOIN agent_project p ON p.id = r.project_id
     ${where} ORDER BY r.started_at DESC LIMIT ${limit}`,
    params,
  )
  return rows.map(runFromRow)
}

/** 单条运行；查无返回 null。 */
export async function getRun(runId: string): Promise<RunItem | null> {
  if (!isTauri) return null
  const db = await getDb()
  const rows = await db.select<RunRowWithProject[]>(
    `SELECT r.*, p.name AS project_name
     FROM agent_run r LEFT JOIN agent_project p ON p.id = r.project_id
     WHERE r.run_id = ?`,
    [runId],
  )
  return rows[0] ? runFromRow(rows[0]) : null
}

/** 该次运行钉住的资产清单（role / skill / mcp_server / mcp_tool / plugin / knowledge / server / rule）。 */
export async function getRunAssetPins(runId: string): Promise<RunAssetPin[]> {
  if (!isTauri) return []
  const db = await getDb()
  const rows = await db.select<
    Array<{ kind: string; ref_id: string; ref_name: string | null; digest: string | null }>
  >(
    'SELECT kind, ref_id, ref_name, digest FROM agent_run_asset_pin WHERE run_id = ? ORDER BY kind, ref_id',
    [runId],
  )
  return rows.map((r) => ({
    kind: r.kind,
    refId: r.ref_id,
    refName: r.ref_name ?? undefined,
    digest: r.digest ?? undefined,
  }))
}

/** 各状态计数（运行列表顶部的分档chip，含「卡着多久」中最关键的两档）。 */
export async function countRunsByStatus(): Promise<Record<AgentRunStatus, number>> {
  const empty = {
    running: 0,
    succeeded: 0,
    partial: 0,
    failed: 0,
    cancelled: 0,
    blocked: 0,
    awaiting_decision: 0,
  } as Record<AgentRunStatus, number>
  if (!isTauri) return empty
  const db = await getDb()
  const rows = await db.select<Array<{ status: string; n: number }>>(
    'SELECT status, COUNT(*) AS n FROM agent_run GROUP BY status',
  )
  for (const r of rows) {
    if (r.status in empty) empty[r.status as AgentRunStatus] = r.n
  }
  return empty
}

/** 历史运行索引行（列表视图，不含全量事件以控传输量）。 */
export interface RunTraceIndexItem {
  runId: string
  agentId?: string
  sessionId?: string
  startedAt?: number
  finishedAt: number
  replyHead: string
  promptTokens: number
  completionTokens: number
  eventCount: number
}

/** 完整轨迹（与 Rust events::get_trace 同构）。 */
export interface RunTraceFull {
  runId: string
  events: Array<Record<string, unknown>>
  thinking: string
  reply: string
  counts: {
    events: number
    thinkingChars: number
    replyChars: number
    promptTokens: number
    completionTokens: number
  }
}

interface TraceRow {
  run_id: string
  agent_id: string | null
  session_id: string | null
  started_at: number | null
  finished_at: number
  thinking: string | null
  reply: string | null
  prompt_tokens: number | null
  completion_tokens: number | null
  events_json: string
}

/** 历史运行索引：按会话或智能体过滤，started_at 倒序，默认最近 20 条。 */
export async function listRunTraces(filter: { sessionId?: string; agentId?: string; limit?: number }): Promise<RunTraceIndexItem[]> {
  if (!isTauri) return []
  const limit = Math.min(Math.max(filter.limit ?? 20, 1), 100)
  const conditions: string[] = []
  const params: unknown[] = []
  if (filter.sessionId) {
    conditions.push('session_id = ?')
    params.push(filter.sessionId)
  }
  if (filter.agentId) {
    conditions.push('agent_id = ?')
    params.push(filter.agentId)
  }
  if (conditions.length === 0) return []
  const db = await getDb()
  const rows = (await db.select<TraceRow[]>(
    `SELECT run_id, agent_id, session_id, started_at, finished_at, reply, prompt_tokens, completion_tokens, events_json, thinking
     FROM agent_run_trace WHERE ${conditions.join(' AND ')}
     ORDER BY started_at DESC LIMIT ${limit}`,
    params,
  )) as TraceRow[]
  return rows.map((r) => ({
    runId: r.run_id,
    agentId: r.agent_id ?? undefined,
    sessionId: r.session_id ?? undefined,
    startedAt: r.started_at ?? undefined,
    finishedAt: r.finished_at,
    replyHead: (r.reply ?? '').split('\n')[0]?.slice(0, 120) ?? '',
    promptTokens: r.prompt_tokens ?? 0,
    completionTokens: r.completion_tokens ?? 0,
    eventCount: (r.events_json.match(/"type"/g) ?? []).length,
  }))
}

/** 完整轨迹读取（回放）；查无返回 null。 */
export async function getRunTrace(runId: string): Promise<RunTraceFull | null> {
  if (!isTauri) return null
  const db = await getDb()
  const rows = (await db.select<TraceRow[]>(
    'SELECT run_id, agent_id, session_id, started_at, finished_at, thinking, reply, prompt_tokens, completion_tokens, events_json FROM agent_run_trace WHERE run_id = ?',
    [runId],
  )) as TraceRow[]
  const r = rows[0]
  if (!r) return null
  let events: Array<Record<string, unknown>>
  try {
    events = JSON.parse(r.events_json) as Array<Record<string, unknown>>
  } catch {
    events = []
  }
  const thinking = r.thinking ?? ''
  return {
    runId: r.run_id,
    events,
    thinking,
    reply: r.reply ?? '',
    counts: {
      events: events.length,
      thinkingChars: thinking.length,
      replyChars: (r.reply ?? '').length,
      promptTokens: r.prompt_tokens ?? 0,
      completionTokens: r.completion_tokens ?? 0,
    },
  }
}

/** 交付包导出结果（台账 D4 第三步）。 */
export interface ExportRunPackageOutput {
  packageDir: string
  files: string[]
  artifactCount: number
  approvalCount: number
}

/** 任务交付包导出：Rust 端查归档 + 拷产物 + 写盘（manifest/trajectory/report/approvals/sources/artifacts）。 */
export async function exportRunPackage(runId: string, outDir: string): Promise<ExportRunPackageOutput> {
  if (!isTauri) throw new Error('非 Tauri 环境不可导出交付包')
  return invoke<ExportRunPackageOutput>('agent_export_run_package', { input: { runId, outDir } })
}

/** 事件级分叉合成结果（台账 D4 收官）：续跑指令 + 进展摘要上下文。 */
export interface BuildEventForkOutput {
  prompt: string
  initialContext: string
  digestEventCount: number
  sessionId: string
}

/** 从归档 run 的事件时间线选分叉点，合成续跑指令（原会话开新一轮）。 */
export async function buildEventFork(runId: string, uptoTsMs: number): Promise<BuildEventForkOutput> {
  if (!isTauri) throw new Error('非 Tauri 环境不可分叉')
  return invoke<BuildEventForkOutput>('agent_build_event_fork', { input: { runId, uptoTsMs } })
}
