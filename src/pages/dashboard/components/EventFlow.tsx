import { useNavigate } from 'react-router-dom'
import { ROUTES, agentChatPath } from '@/core/router/paths'
import { formatRelativeTime } from '@/utils/format'
import type { WorkbenchEvent } from '@/core/mapper/workbench-mapper'

interface EventFlowProps {
  events: WorkbenchEvent[]
}

/** 最近事件：run 终态归档（reply 摘要），点击进对应会话。 */
export function EventFlow({ events }: EventFlowProps) {
  const nav = useNavigate()
  return (
    <section className="wb-card">
      <header className="wb-card__head">
        <h3>最近事件</h3>
        <span className="wb-card__more" onClick={() => nav(ROUTES.agentStudio)}>
          全部日志 →
        </span>
      </header>
      <div className="wb-card__body">
        {events.length === 0 && <div className="wb-empty">暂无事件</div>}
        <div className="wb-flow">
          {events.map((e) => (
            <div
              className="wb-flow__item"
              key={e.runId}
              onClick={() => nav(agentChatPath(e.agentId))}
            >
              <span className="wb-flow__dot" />
              <div className="wb-flow__main">
                <p>
                  <span className="wb-flow__tag">{e.agentName}</span>
                  {e.summary}
                </p>
                <time>
                  {formatRelativeTime(e.finishedAt)} · {e.promptTokens + e.completionTokens} tokens
                </time>
              </div>
            </div>
          ))}
        </div>
      </div>
    </section>
  )
}
