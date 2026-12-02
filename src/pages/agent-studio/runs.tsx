/**
 * 运行记录（路由 /agent-studio/runs）——AgentStudio 升级 M0「运行身份」的可见面。
 *
 * 这一页存在的理由（方案 .workspace/.future/AgentStudio升级/AgentStudio升级方案-v1.md §2 #2/#3）：
 * 旧实现里 run_id 是 Rust 私有量、事件流只在终态归档，所以「卡住的运行」「崩掉的运行」
 * 「被杀的运行」在库里根本没有痕迹，用户只能刷新页面赌它还在。
 * v42 起每次运行起播即建档，本页就是那份账：状态、耗时、token、当时用了哪些能力、为什么没跑完。
 *
 * 数据全部经 `@/core/mapper/agent-run-trace-mapper`（写入方在 Rust 引擎侧，本页只读）。
 */
import { useCallback, useEffect, useMemo, useState } from 'react'
import { useNavigate } from 'react-router-dom'
import { listen } from '@tauri-apps/api/event'
import { CircleStop, RefreshCw, Rows3, Sparkles, Wrench, FileText, Radio } from 'lucide-react'
import { Button, Tag, Drawer, Descriptions, ListState, Segmented, Select } from '@/components/ui'
import {
  countRunsByStatus,
  getRunAssetPins,
  listRuns,
  type RunAssetPin,
  type RunItem,
} from '@/core/mapper/agent-run-trace-mapper'
import { listAgents } from '@/core/mapper/agent-mapper'
import { agentEditPath } from '@/core/router/paths'
import { isTauri } from '@/core/config'
import { formatDateTime, formatDuration, formatRelativeTime } from '@/utils/format'
import {
  PIN_KIND_LABELS,
  STATUS_META,
  STATUS_ORDER,
  endedReasonLabel,
} from './runs-meta'
import type { AgentRunStatus } from '@/types/database'
import './runs.scss'

/**
 * 工作区路径只展示末两级。
 * 不用 CSS 右对齐截断（`direction: rtl` 会让反斜杠路径按 bidi 规则重排、显示成乱序），
 * 也不做左截断——`E:\Codes\ABC\…` 恰好把真正标识工程的末段切没了。
 */
function workspaceTail(path: string | undefined): string {
  if (!path) return '未指定工作区'
  const parts = path.split(/[\\/]+/).filter(Boolean)
  if (parts.length <= 2) return path
  return `…/${parts.slice(-2).join('/')}`
}

export default function RunRecordsPage() {
  const navigate = useNavigate()
  const [loading, setLoading] = useState(true)
  const [error, setError] = useState<string | null>(null)
  const [runs, setRuns] = useState<RunItem[]>([])
  const [statusFilter, setStatusFilter] = useState<'all' | AgentRunStatus>('all')
  const [agentFilter, setAgentFilter] = useState<string>('all')
  const [agentNames, setAgentNames] = useState<Record<string, string>>({})
  const [counts, setCounts] = useState<Record<AgentRunStatus, number> | null>(null)
  const [detail, setDetail] = useState<RunItem | null>(null)
  const [pins, setPins] = useState<RunAssetPin[]>([])

  const reload = useCallback(async () => {
    setLoading(true)
    setError(null)
    try {
      const [list, byStatus] = await Promise.all([
        listRuns({
          agentId: agentFilter === 'all' ? undefined : agentFilter,
          status: statusFilter === 'all' ? undefined : statusFilter,
          limit: 200,
        }),
        countRunsByStatus(),
      ])
      setRuns(list)
      setCounts(byStatus)
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e))
    } finally {
      setLoading(false)
    }
  }, [agentFilter, statusFilter])

  useEffect(() => {
    void reload()
  }, [reload])

  /** 角色名一次拉齐（量级小），列表显示名称快照缺失时回填当前名。 */
  useEffect(() => {
    if (!isTauri) return
    listAgents()
      .then((as) => setAgentNames(Object.fromEntries(as.map((a) => [a.id, a.name]))))
      .catch(() => setAgentNames({}))
  }, [])

  /**
   * 活刷新：起播与终态三个事件到就重查。
   * 不做轮询——轮询会在无人查看时也持续打库，而事件本身就代表"有变化"。
   */
  useEffect(() => {
    if (!isTauri) return
    const events = ['agent-run-started', 'agent-task-done', 'agent-task-error']
    const unsubs = events.map((ev) => listen(ev, () => void reload()))
    return () => {
      unsubs.forEach((p) => void p.then((fn) => fn()))
    }
  }, [reload])

  const openDetail = useCallback((run: RunItem) => {
    setDetail(run)
    getRunAssetPins(run.runId).then(setPins).catch(() => setPins([]))
  }, [])

  const agentLabel = useCallback(
    (r: RunItem) => r.agentName ?? agentNames[r.agentId] ?? '角色已删除',
    [agentNames],
  )

  const filterOptions = useMemo(
    () => [
      { value: 'all', label: counts ? `全部 ${Object.values(counts).reduce((a, b) => a + b, 0)}` : '全部' },
      ...STATUS_ORDER.map((s) => ({
        value: s,
        label: counts ? `${STATUS_META[s].label} ${counts[s]}` : STATUS_META[s].label,
      })),
    ],
    [counts],
  )

  const agentOptions = useMemo(() => {
    const ids = new Set(runs.map((r) => r.agentId))
    return [
      { value: 'all', label: '全部角色' },
      ...[...ids].map((id) => ({ value: id, label: agentNames[id] ?? id })),
    ]
  }, [runs, agentNames])

  return (
    <div className="runs">
      <header className="runs__head">
        <div>
          <h2 className="runs__title">运行记录</h2>
          <p className="runs__lead">
            每次运行一条账：状态、耗时、花掉多少、当时挂了哪些能力、为什么没跑完。
            关应用再打开，历史还在这里。
          </p>
        </div>
        <Button variant="soft" size="sm" onClick={() => void reload()}>
          <RefreshCw size={14} />
          刷新
        </Button>
      </header>

      <div className="runs__toolbar">
        <Segmented
          value={statusFilter}
          options={filterOptions}
          onChange={(v) => setStatusFilter(v as 'all' | AgentRunStatus)}
        />
        <Select
          value={agentFilter}
          options={agentOptions}
          onChange={(v) => setAgentFilter(v as string)}
          className="runs__agent-select"
        />
      </div>

      <ListState
        loading={loading}
        error={error}
        empty={runs.length === 0}
        emptyText="还没有运行记录。到智能体里发一句话，这里就会出现第一条。"
        onRetry={() => void reload()}
        className="runs__list"
      >
        {runs.map((r) => {
          const meta = STATUS_META[r.status]
          const live = r.status === 'running' || r.status === 'awaiting_decision'
          return (
            <button
              type="button"
              key={r.runId}
              className={`runs__row${live ? ' is-live' : ''}`}
              onClick={() => openDetail(r)}
            >
              <span className="runs__row-status">
                <Tag variant={meta.variant}>{meta.label}</Tag>
              </span>
              <span className="runs__row-agent">
                <span className="runs__row-name">{agentLabel(r)}</span>
                <span className="runs__row-workspace" title={r.workspace ?? ''}>
                  {workspaceTail(r.workspace)}
                </span>
              </span>
              <span className="runs__row-nums">
                <span className="runs__row-num" title="墙钟耗时">
                  <Radio size={12} />
                  {formatDuration(r.wallMs)}
                </span>
                <span className="runs__row-num" title="token 用量（输入+输出）">
                  <Sparkles size={12} />
                  {(r.promptTokens + r.completionTokens).toLocaleString()}
                </span>
                <span className="runs__row-num" title="事件流是否已归档">
                  <FileText size={12} />
                  {r.tracePersisted ? '有轨迹' : '无轨迹'}
                </span>
              </span>
              <span className="runs__row-time" title={formatDateTime(r.startedAt)}>
                {formatRelativeTime(r.startedAt)}
              </span>
            </button>
          )
        })}
      </ListState>

      <Drawer
        open={!!detail}
        width={620}
        title={detail ? `运行 ${detail.runId}` : ''}
        onClose={() => setDetail(null)}
      >
        {detail && (
          <div className="runs__detail">
            <Descriptions column={1} size="small" bordered>
              <Descriptions.Item label="状态">
                <Tag variant={STATUS_META[detail.status].variant}>
                  {STATUS_META[detail.status].label}
                </Tag>
              </Descriptions.Item>
              <Descriptions.Item label="角色">{agentLabel(detail)}</Descriptions.Item>
              <Descriptions.Item label="开始">{formatDateTime(detail.startedAt)}</Descriptions.Item>
              <Descriptions.Item label="耗时">{formatDuration(detail.wallMs)}</Descriptions.Item>
              <Descriptions.Item label="模型">{detail.llmModel ?? '未记录'}</Descriptions.Item>
              <Descriptions.Item label="工作区">
                {detail.workspace ?? '未指定'}
              </Descriptions.Item>
              <Descriptions.Item label="token">
                输入 {detail.promptTokens.toLocaleString()} / 输出{' '}
                {detail.completionTokens.toLocaleString()}
              </Descriptions.Item>
              {detail.endedReason && (
                <Descriptions.Item label="终态原因">
                  {endedReasonLabel(detail.endedReason)}
                </Descriptions.Item>
              )}
              {detail.error && <Descriptions.Item label="错误">{detail.error}</Descriptions.Item>}
              {!detail.tracePersisted && detail.status !== 'running' && (
                <Descriptions.Item label="轨迹">
                  本轮事件流未归档（进程在终态前就没了，或有事件但落库失败）
                </Descriptions.Item>
              )}
            </Descriptions>

            <h4 className="runs__detail-sub">
              <Wrench size={14} />
              本次运行挂载的能力快照
            </h4>
            {pins.length === 0 ? (
              <p className="runs__detail-empty">没有快照记录。</p>
            ) : (
              <ul className="runs__pins">
                {pins.map((p) => (
                  <li key={`${p.kind}-${p.refId}`} className="runs__pin">
                    <span className="runs__pin-kind">{PIN_KIND_LABELS[p.kind] ?? p.kind}</span>
                    <span className="runs__pin-name">{p.refName || p.refId}</span>
                    {p.digest && <code className="runs__pin-digest">{p.digest}</code>}
                  </li>
                ))}
              </ul>
            )}

            <div className="runs__detail-actions">
              <Button
                variant="soft"
                size="sm"
                onClick={() => navigate(agentEditPath(detail.agentId))}
              >
                <Rows3 size={14} />
                打开该角色
              </Button>
              <Button
                variant="ghost"
                size="sm"
                onClick={() => {
                  setDetail(null)
                  void reload()
                }}
              >
                <CircleStop size={14} />
                关闭并重查
              </Button>
            </div>
          </div>
        )}
      </Drawer>
    </div>
  )
}
