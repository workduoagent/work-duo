import { useMemo } from 'react'
import { Alert } from '@/components/ui'
import { useWorkbench } from './hooks/useWorkbench'
import { RunBoard } from './components/RunBoard'
import { ResumeCard, LaunchCard } from './components/SideCards'
import { EventFlow } from './components/EventFlow'
import './index.scss'

/**
 * 工作台（控制塔，2026-10-13 设计定稿）。
 *
 * 定位：回答「我的任务现在怎么样了，有没有卡住等我的」——多异步任务
 * （智能体分钟级运行 + 小分队多成员并行 + 四类人工门禁挂起）的全局态势，
 * 此前产品里没有任何一屏能回答。
 *
 * 数据分工：
 *  - 活跃 run / 门禁挂起 → Rust `workbench_overview`（运行态在内存 registry）
 *  - 小分队运行 / 今日统计 / 最近会话 / 事件流 → workbench-mapper（SQLite）
 *  - 增量刷新 → 门禁与终态事件 debounce 500ms（见 useWorkbench）
 *
 * 前身 F042「数字墙」首页已由本页替代；菜单入口「工作台」由 TopBar 提供。
 */
export default function WorkbenchPage() {
  const { overview, squads, stats, sessions, events, agentNames, loading, partialError } =
    useWorkbench()

  /** 快速开工候选：最近有会话的智能体优先，其次按注册顺序。 */
  const launchAgents = useMemo(() => {
    const fromSessions = sessions.map((s) => ({
      id: s.agentCode,
      name: agentNames[s.agentCode] || s.agentName,
    }))
    const fromRegistry = Object.entries(agentNames).map(([id, name]) => ({ id, name }))
    const seen = new Set<string>()
    const merged: Array<{ id: string; name: string }> = []
    for (const a of [...fromSessions, ...fromRegistry]) {
      if (!seen.has(a.id)) {
        seen.add(a.id)
        merged.push(a)
      }
    }
    return merged
  }, [sessions, agentNames])

  return (
    <div className="wb">
      {partialError && (
        <Alert
          type="warning"
          showIcon
          message="部分数据加载失败"
          description="工作台某些区块可能显示旧数据。若持续出现，请查看日志（设置 → 关于）。"
        />
      )}

      {/* 态势摘要条 */}
      <div className="wb-sumbar">
        <div className="wb-sum">
          <span className="n wb-sum__n--run">{overview.activeRuns.length}</span>
          <span className="l">运行中<br />小分队 {squads.length}</span>
        </div>
        <div className="wb-sum">
          <span className="n wb-sum__n--warn">{overview.pendings.length}</span>
          <span className="l">待你决策<br />门禁挂起</span>
        </div>
        <div className="wb-sum">
          <span className="n wb-sum__n--ok">{stats?.done ?? '—'}</span>
          <span className="l">今日完成<br />失败 {stats?.failed ?? '—'}</span>
        </div>
        <div className="wb-sum">
          <span className="n">{stats ? stats.rounds + stats.squadRounds : '—'}</span>
          <span className="l">今日轮次<br />Token {stats ? formatTokens(stats.tokens) : '—'}</span>
        </div>
        <div className="wb-sum">
          <span className="n">{stats?.agents ?? '—'}</span>
          <span className="l">智能体<br />小分队 {stats?.squads ?? '—'}</span>
        </div>
      </div>

      <div className="wb-mid">
        <RunBoard
          activeRuns={overview.activeRuns}
          pendings={overview.pendings}
          squads={squads}
          agentNames={agentNames}
        />
        <div className="wb-side">
          <ResumeCard sessions={sessions} agentNames={agentNames} />
          <LaunchCard agents={launchAgents} />
        </div>
      </div>

      <div className="wb-flowwrap">
        <EventFlow events={events} />
      </div>

      {loading && <div className="wb-loading">加载中…</div>}
    </div>
  )
}

/** token 数缩写（1.2M / 340K）。 */
function formatTokens(n: number): string {
  if (n >= 1_000_000) return (n / 1_000_000).toFixed(1) + 'M'
  if (n >= 1_000) return (n / 1_000).toFixed(0) + 'K'
  return String(n)
}
