import { useCallback, useEffect, useRef, useState } from 'react'
import { invoke } from '@tauri-apps/api/core'
import { useTauriEvent } from '@/hooks/useTauriEvent'
import { fe } from '@/core/logBridge'
import { listAgents } from '@/core/mapper/agent-mapper'
import {
  getActiveSquadRuns,
  getRecentEvents,
  getRecentSessions,
  getTodayStats,
  type ActiveSquadRun,
  type RecentSession,
  type TodayStats,
  type WorkbenchEvent,
} from '@/core/mapper/workbench-mapper'

/** Rust `workbench_overview` 返回的单条运行简报（camelCase 序列化）。 */
export interface WorkbenchRunBrief {
  runId: string
  agentId: string
  sessionId: string | null
  startedAt: number
  /** 门禁挂起摘要：{kind:'tool'|'plan'|'recovery', ...}，无挂起时缺省。
   *  request 形状随 kind 而异（tool=审批请求 / recovery=恢复请求），
   *  字段取并集 + 索引签名，展示层按需读取。 */
  pending?: {
    kind: 'tool' | 'plan' | 'recovery'
    request?: {
      title?: string
      description?: string
      toolName?: string
      reason?: string
      [k: string]: unknown
    }
    goal?: string
    stepCount?: number
  }
}

interface WorkbenchOverview {
  activeRuns: WorkbenchRunBrief[]
  pendings: WorkbenchRunBrief[]
}

/** 智能体名映射（运行简报只有 agentId，展示需要名字）。 */
export type AgentNameMap = Record<string, string>

export interface WorkbenchData {
  overview: WorkbenchOverview
  squads: ActiveSquadRun[]
  stats: TodayStats | null
  sessions: RecentSession[]
  events: WorkbenchEvent[]
  agentNames: AgentNameMap
  loading: boolean
  /** 任一数据源失败为 true（顶部 Alert），不阻塞其余区块。 */
  partialError: boolean
  /** 30s 自增 tick（耗时文本依赖它重渲染）。 */
  tick: number
  refresh: () => void
}

const EMPTY: WorkbenchData = {
  overview: { activeRuns: [], pendings: [] },
  squads: [],
  stats: null,
  sessions: [],
  events: [],
  agentNames: {},
  loading: true,
  partialError: false,
  tick: 0,
  refresh: () => {},
}

/**
 * 控制塔数据 hook：一次装载 + 事件驱动增量刷新。
 *
 * 刷新策略：挂起/终态/小分队事件到达后 debounce 500ms 全量重查（查询都是
 * 轻量 SQL + 内存 registry，全量比增量合并简单可靠）；高频 thinking/token
 * 事件不订阅，避免刷新风暴。
 */
export function useWorkbench(): WorkbenchData {
  const [data, setData] = useState<Omit<WorkbenchData, 'refresh'>>(EMPTY)
  const timer = useRef<number | null>(null)
  // 30s 自增，仅驱动耗时文本重渲染
  const [tick, setTick] = useState(0)

  const load = useCallback(async () => {
    const [ov, squads, stats, sessions, events, agents] = await Promise.allSettled([
      invoke<WorkbenchOverview>('workbench_overview'),
      getActiveSquadRuns(),
      getTodayStats(),
      getRecentSessions(6),
      getRecentEvents(10),
      listAgents(),
    ])
    if (ov.status === 'rejected') {
      // overview 失败单独记日志（最核心数据源；多为非 Tauri 环境或旧版本后端）
      const msg = ov.reason instanceof Error ? ov.reason.message : String(ov.reason)
      fe.warn('workbench', `workbench_overview 加载失败：${msg}`)
    }
    const names: AgentNameMap = {}
    if (agents.status === 'fulfilled') {
      for (const a of agents.value) names[a.id] = a.name
    }
    setData((prev) => ({
      overview: ov.status === 'fulfilled' ? ov.value : prev.overview,
      squads: squads.status === 'fulfilled' ? squads.value : prev.squads,
      stats: stats.status === 'fulfilled' ? stats.value : prev.stats,
      sessions: sessions.status === 'fulfilled' ? sessions.value : prev.sessions,
      events: events.status === 'fulfilled' ? events.value : prev.events,
      agentNames: names,
      loading: false,
      partialError: [ov, squads, stats, sessions, events].some((r) => r.status === 'rejected'),
      tick: prev.tick,
    }))
  }, [])

  const refresh = useCallback(() => {
    if (timer.current) window.clearTimeout(timer.current)
    timer.current = window.setTimeout(() => void load(), 500)
  }, [load])

  useEffect(() => {
    void load()
    // 30s 轻量 tick：驱动「已跑 X 分钟」这类耗时文本更新（不做全量重查）。
    const tick = window.setInterval(() => setTick((n) => n + 1), 30_000)
    return () => {
      window.clearInterval(tick)
      if (timer.current) window.clearTimeout(timer.current)
    }
  }, [load])

  // 终态与门禁事件 → 防抖全量刷新。
  // 🔴 刻意不订阅 agent-event：它是聚合通道（含流式 chunk / host_exec_output
  // 增量输出），高频到达会让控制塔刷新风暴；终态与门禁各有专用事件（下）。
  const done = useTauriEvent('agent-task-done', refresh)
  const approval = useTauriEvent('agent-awaiting-approval', refresh)
  const choice = useTauriEvent('agent-choice-needed', refresh)
  const recovery = useTauriEvent('agent-recovery-needed', refresh)
  const plan = useTauriEvent('agent-plan-approval-needed', refresh)
  const squadRound = useTauriEvent('agent-squad-round', refresh)
  const squadMember = useTauriEvent('squad-member-event', refresh)
  const squadApproval = useTauriEvent('squad-awaiting-approval', refresh)
  void [done, approval, choice, recovery, plan, squadRound, squadMember, squadApproval]

  return { ...data, tick, refresh }
}
