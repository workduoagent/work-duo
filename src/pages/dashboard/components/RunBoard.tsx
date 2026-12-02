import { useNavigate } from 'react-router-dom'
import { Bot, Users, ChevronRight } from 'lucide-react'
import { ROUTES, agentChatPath } from '@/core/router/paths'
import type { AgentNameMap, WorkbenchRunBrief } from '../hooks/useWorkbench'

/** 挂起时长文案；超过 15 分钟标红提示。 */
function hangDuration(startedAt: number): { text: string; late: boolean } {
  const mins = Math.max(0, Math.floor((Date.now() - startedAt) / 60000))
  const text = mins >= 60 ? `已挂起 ${Math.floor(mins / 60)} 小时 ${mins % 60} 分` : `已挂起 ${mins} 分钟`
  return { text, late: mins >= 15 }
}

/** 门禁类型 → 展示元组（badge 文案 / 样式类）。 */
function pendingMeta(p: NonNullable<WorkbenchRunBrief['pending']>): { badge: string; cls: string } {
  switch (p.kind) {
    case 'tool':
      return { badge: '高危审批', cls: 'p-approve' }
    case 'plan':
      return { badge: '计划门禁', cls: 'p-plan' }
    case 'recovery':
      return { badge: '失败恢复', cls: 'p-recovery' }
  }
}

/** 挂起摘要（一句话说清等的是什么）。 */
function pendingSummary(p: NonNullable<WorkbenchRunBrief['pending']>): string {
  switch (p.kind) {
    case 'tool':
      return p.request?.description || `请求执行 ${p.request?.toolName || '工具'}`
    case 'plan':
      return `规划已完成（${p.stepCount ?? '?'} 步）：${p.goal || ''}`
    case 'recovery':
      return p.request ? `「${p.request.title}」${p.request.reason}` : '子任务失败，等待恢复决策'
  }
}

/** 运行耗时文案。 */
function runDuration(startedAt: number): string {
  const s = Math.max(0, Math.floor((Date.now() - startedAt) / 1000))
  if (s < 60) return `${s} 秒`
  const m = Math.floor(s / 60)
  if (m < 60) return `${m} 分钟`
  return `${Math.floor(m / 60)} 小时 ${m % 60} 分`
}

interface RunBoardProps {
  activeRuns: WorkbenchRunBrief[]
  pendings: WorkbenchRunBrief[]
  squads: Array<{ sessionId: string; squadName: string; mode: string; title: string; startedAt: number }>
  agentNames: AgentNameMap
}

/**
 * 运行态势：挂起待决策置顶（琥珀警示块）+ 活跃运行列表。
 *
 * 🔴 HITL 决策不在本页提交（铁律：决策收敛在会话页 DecisionCenter），
 * 挂起卡只提供「去处理」跳转。
 */
export function RunBoard({ activeRuns, pendings, squads, agentNames }: RunBoardProps) {
  const nav = useNavigate()
  const nameOf = (id: string) => agentNames[id] || id
  const isEmpty = activeRuns.length === 0 && pendings.length === 0 && squads.length === 0

  return (
    <section className="wb-card">
      <header className="wb-card__head">
        <h3>运行态势</h3>
        {pendings.length > 0 && <span className="wb-card__cnt wb-card__cnt--hot">{pendings.length} 待决策</span>}
        {activeRuns.length > 0 && <span className="wb-card__cnt">{activeRuns.length} 运行中</span>}
        {squads.length > 0 && <span className="wb-card__cnt">{squads.length} 小分队</span>}
      </header>
      <div className="wb-card__body">
        {isEmpty && (
          <div className="wb-empty">
            <div className="wb-empty__ic">🌙</div>
            没有进行中的任务
            <br />
            从右侧「快速开工」发起，或去小分队页触发编排
          </div>
        )}

        {pendings.map((p) => {
          const meta = pendingMeta(p.pending!)
          const hang = hangDuration(p.startedAt)
          return (
            <div className="wb-pending" key={`pd-${p.runId}`}>
              <div className="wb-pending__head">
                <span className={`wb-pending__badge ${meta.cls}`}>{meta.badge}</span>
                <span className="wb-pending__title">{nameOf(p.agentId)}</span>
                <span className="wb-pending__dur">{hang.text}</span>
              </div>
              <div className="wb-pending__desc">{pendingSummary(p.pending!)}</div>
              <div className="wb-pending__foot">
                <span className="wb-pending__id">{p.runId}</span>
                <span className="wb-pending__acts">
                  <button type="button" className="wb-mini wb-mini--pri" onClick={() => nav(agentChatPath(p.agentId))}>
                    去处理
                  </button>
                </span>
              </div>
            </div>
          )
        })}

        {activeRuns.map((r) => (
          <div
            className="wb-run"
            key={`run-${r.runId}`}
            onClick={() => nav(agentChatPath(r.agentId))}
          >            <span className="wb-run__kind wb-run__kind--agent">
              <Bot size={16} />
            </span>
            <div className="wb-run__main">
              <div className="wb-run__title">{nameOf(r.agentId)}</div>
              <div className="wb-run__meta">
                <span>单智能体</span>
                <span className="wb-run__sep">·</span>
                <span className="wb-run__dur">已跑 {runDuration(r.startedAt)}</span>
              </div>
            </div>
            <span className="wb-run__act">
              <ChevronRight size={15} />
            </span>
          </div>
        ))}

        {squads.map((s) => (
          <div
            className="wb-run"
            key={`sq-${s.sessionId}`}
            onClick={() => nav(ROUTES.squadsWorkspace)}
          >
            <span className="wb-run__kind wb-run__kind--squad">
              <Users size={16} />
            </span>
            <div className="wb-run__main">
              <div className="wb-run__title">
                {s.squadName}
                <span className="wb-run__mode">{s.mode}</span>
              </div>
              <div className="wb-run__meta">
                <span>{s.title}</span>
                <span className="wb-run__sep">·</span>
                <span className="wb-run__dur">已跑 {runDuration(s.startedAt)}</span>
              </div>
            </div>
            <span className="wb-run__act">
              <ChevronRight size={15} />
            </span>
          </div>
        ))}
      </div>
    </section>
  )
}
