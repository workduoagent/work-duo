import { useNavigate } from 'react-router-dom'
import { Plus } from 'lucide-react'
import { ROUTES, agentChatPath, agentNewPath } from '@/core/router/paths'
import { formatRelativeTime } from '@/utils/format'
import type { AgentNameMap } from '../hooks/useWorkbench'
import type { RecentSession } from '@/core/mapper/workbench-mapper'

const AVT_COLORS = ['#2563eb', '#7c3aed', '#0891b2', '#16a34a', '#d97706', '#db2777']
/** 名字 → 稳定取色（同一名字颜色不漂移）。 */
function avtColor(name: string): string {
  let h = 0
  for (let i = 0; i < name.length; i++) h = (h * 31 + name.charCodeAt(i)) >>> 0
  return AVT_COLORS[h % AVT_COLORS.length]
}

interface ResumeCardProps {
  sessions: RecentSession[]
  agentNames: AgentNameMap
}

/** 继续工作：最近会话（进行中置顶由 mapper 排序保证），点击直达会话页。 */
export function ResumeCard({ sessions, agentNames }: ResumeCardProps) {
  const nav = useNavigate()
  return (
    <section className="wb-card">
      <header className="wb-card__head">
        <h3>继续工作</h3>
        <span className="wb-card__more" onClick={() => nav(ROUTES.agentStudio)}>
          全部会话 →
        </span>
      </header>
      <div className="wb-card__body">
        {sessions.length === 0 && <div className="wb-empty">暂无会话记录</div>}
        {sessions.map((s) => {
          const name = agentNames[s.agentCode] || s.agentName
          return (
            <div
              className="wb-resume"
              key={s.id}
              onClick={() => nav(agentChatPath(s.agentCode))}
            >
              <span className="wb-resume__avt" style={{ background: avtColor(name) }}>
                {name.slice(0, 1)}
              </span>
              <div className="wb-resume__main">
                <div className="wb-resume__title">{s.title}</div>
                <div className="wb-resume__meta">
                  {name}
                  {s.status === 'RUNNING' && <i className="wb-resume__live" />}
                  <span>· {s.rounds} 轮</span>
                </div>
              </div>
              <time>{formatRelativeTime(s.lastActiveAt)}</time>
            </div>
          )
        })}
      </div>
    </section>
  )
}

interface LaunchCardProps {
  /** 最近使用的智能体（id + 名字；点击跳该智能体会话）。 */
  agents: Array<{ id: string; name: string }>
}

/** 快速开工：常用智能体一键进入 + 新建入口。 */
export function LaunchCard({ agents }: LaunchCardProps) {
  const nav = useNavigate()
  return (
    <section className="wb-card">
      <header className="wb-card__head">
        <h3>快速开工</h3>
        <span className="wb-card__more" onClick={() => nav(ROUTES.agentStudio)}>
          管理 →
        </span>
      </header>
      <div className="wb-card__body">
        <div className="wb-launch">
          {agents.slice(0, 4).map((a) => (
            <button
              type="button"
              className="wb-launch__item"
              key={a.id}
              onClick={() => nav(agentChatPath(a.id))}
            >
              <span className="wb-resume__avt" style={{ background: avtColor(a.name) }}>
                {a.name.slice(0, 1)}
              </span>
              <span className="wb-launch__nm">{a.name}</span>
            </button>
          ))}
          <button type="button" className="wb-launch__new" onClick={() => nav(agentNewPath)}>
            <Plus size={13} /> 新建智能体
          </button>
        </div>
      </div>
    </section>
  )
}
