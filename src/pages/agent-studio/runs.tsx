/**
 * 运行记录（路由 /agent-studio/runs）——AgentStudio 升级 M0「运行身份」的可见面。
 *
 * 这一页存在的理由（方案 .workspace/.future/AgentStudio升级/AgentStudio升级方案-v1.md §2 #2/#3）：
 * 旧实现里 run_id 是 Rust 私有量、事件流只在终态归档，所以「卡住的运行」「崩掉的运行」
 * 「被杀的运行」在库里根本没有痕迹，用户只能刷新页面赌它还在。
 * v42 起每次运行起播即建档，本页就是那份账：状态、耗时、token、当时用了哪些能力、为什么没跑完。
 *
 * M2（定义层）在这一页加了三处：本次绑定的工程、角色钉从「16 位摘要」换成可点的版本号
 * （点开就是**那一版**的角色定义正文）、以及起播时装载的规矩文件清单（kind=rule）。
 *
 * 数据全部经 `@/core/mapper/agent-run-trace-mapper`（写入方在 Rust 引擎侧，本页只读）。
 */
import { useCallback, useEffect, useMemo, useState } from 'react'
import { useNavigate } from 'react-router-dom'
import { listen } from '@tauri-apps/api/event'
import { invoke } from '@tauri-apps/api/core'
import { useNotify } from '@/components/ui/notify'
import { CircleStop, RefreshCw, Rows3, Sparkles, Wrench, FileText, Radio, ScrollText, Activity, RotateCcw, FileDiff, Gauge, Play } from 'lucide-react'
import { Button, Tag, Drawer, Descriptions, ListState, Modal, Segmented, Select } from '@/components/ui'
import { MarkdownRenderer } from '@/components/markdown/MarkdownRenderer'
import {
  countRunsByStatus,
  getRunAssetPins,
  listRuns,
  type RunAssetPin,
  type RunItem,
  type RunResumeCheck,
} from '@/core/mapper/agent-run-trace-mapper'
import { getDefinitionRevision, listAgents } from '@/core/mapper/agent-mapper'
import { listRunHealth, type RunHealthCheck } from '@/core/mapper/agent-health-mapper'
import { getRunCost, cacheVerdictText, type RunCost } from '@/core/mapper/run-cost'
import { listModels } from '@/core/mapper/model-mapper'
import { pickProtocolByModelName, type ModelConfig } from '@/core/file/model-file'
import {
  groupChangesByFile,
  hunkLineText,
  listRunChanges,
  restoreFileToRunStart,
  revertChange,
  type RunChange,
} from '@/core/mapper/agent-change-mapper'
import { agentEditPath } from '@/core/router/paths'
import { isTauri } from '@/core/config'
import { formatDateTime, formatDuration, formatRelativeTime } from '@/utils/format'
import {
  CHANGE_OP_LABELS,
  COST_CHECK_LABELS,
  PIN_KIND_LABELS,
  RESUMABLE_STATUSES,
  STATUS_META,
  STATUS_ORDER,
  endedReasonLabel,
  hunkLabel,
  resumeBlockLabel,
  snapshotBytes,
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
  const { message } = useNotify()
  const [loading, setLoading] = useState(true)
  const [error, setError] = useState<string | null>(null)
  const [runs, setRuns] = useState<RunItem[]>([])
  const [statusFilter, setStatusFilter] = useState<'all' | AgentRunStatus>('all')
  const [agentFilter, setAgentFilter] = useState<string>('all')
  const [agentNames, setAgentNames] = useState<Record<string, string>>({})
  const [counts, setCounts] = useState<Record<AgentRunStatus, number> | null>(null)
  const [detail, setDetail] = useState<RunItem | null>(null)
  const [pins, setPins] = useState<RunAssetPin[]>([])
  /**
   * T5-c 断点续跑：这条中断运行"能不能续、不能的话是因为什么"。
   * `null` 有两种意思，界面分开处理——没查完 / 这次运行压根不是中断态（不查）。
   */
  const [resume, setResume] = useState<RunResumeCheck | null>(null)
  const [resuming, setResuming] = useState(false)
  /** T2 活体检查结果（agent_run_health）。空数组 = 这个工程没声明检查，或全部未跑。 */
  const [health, setHealth] = useState<RunHealthCheck[]>([])
  /** T3 回退确认（danger 二次确认——它会覆盖整个工作区的业务文件，必须让后果先看见）。 */
  const [rollback, setRollback] = useState<{ busy: boolean } | null>(null)
  /**
   * T3-b 逐块改动台账（agent_run_change）。
   * 空数组的意思是「没记到逐块改动」，**不等于「这次运行没改文件」**——
   * zip 解压 / 下载存盘 / 沙箱脚本 / 插件写入都不落这张表（见下方覆盖面文案）。
   */
  const [changes, setChanges] = useState<RunChange[]>([])
  /**
   * T3-c 成本归因。`null` = 这次运行没有归档轨迹（卡住/被杀的运行压根没有 trace 行），
   * 这时候要说"无法逐步归因"，不能显示一张全 0 的表——那会被读成"这次没花钱"。
   */
  const [cost, setCost] = useState<RunCost | null>(null)
  /**
   * §5.8 的成本归因要知道这条运行说的是哪种方言，而 `agent_run` 只留了模型名（没有协议列），
   * 所以拿模型表回查。模型表整页共用一份、进页面读一次即可——每开一个抽屉查一遍库是白烧。
   */
  const [modelRows, setModelRows] = useState<ModelConfig[]>([])
  /**
   * 撤销一块 / 恢复整个文件的二次确认。
   * 被拒的原因要留在框里而不是闪一条 toast：拦住的是「这个文件后面还有 3 处改动」
   * 这种用户读完才能决定下一步的信息，一闪而过等于没告知。
   */
  const [changeAction, setChangeAction] = useState<
    { kind: 'revert'; change: RunChange } | { kind: 'restore'; path: string } | null
  >(null)
  const [changeBusy, setChangeBusy] = useState(false)
  const [changeError, setChangeError] = useState<string | null>(null)
  /**
   * M2 角色定义还原：点角色钉上的 `v3` 才去库里取那一版正文（不在列表里预取，
   * 一条定义文档 1~3KB，200 条运行全取就是白烧一次查询）。
   * null = 没打开；loading 用于区分"还在查"与"那一版不存在"。
   */
  const [definition, setDefinition] = useState<{
    revision: number
    text: string
  } | null>(null)
  const [definitionLoading, setDefinitionLoading] = useState(false)
  const [definitionMissing, setDefinitionMissing] = useState<number | null>(null)

  const openDefinition = useCallback(async (agentId: string, revision: number) => {
    setDefinitionLoading(true)
    setDefinitionMissing(null)
    try {
      const rev = await getDefinitionRevision(agentId, revision)
      if (rev) setDefinition({ revision, text: rev.definition })
      else setDefinitionMissing(revision)
    } finally {
      setDefinitionLoading(false)
    }
  }, [])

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
   * 活刷新：起播、终态、以及**挂起/复原**（`agent-run-status`，T5-a）三个事件到就重查。
   * 不做轮询——轮询会在无人查看时也持续打库，而事件本身就代表"有变化"。
   * 少了 `agent-run-status`，"等你点头"这一档就只能靠手动刷新才看得见（T5-a 修一半）。
   */
  useEffect(() => {
    void listModels()
      .then(setModelRows)
      .catch(() => setModelRows([]))
  }, [])

  /** 抽屉里这条运行的生效协议；查不到（模型已删 / 同名多条不一致）就是 undefined，归因句随之不写。 */
  const runProtocol = useMemo(
    () => pickProtocolByModelName(modelRows, detail?.llmModel),
    [modelRows, detail],
  )

  useEffect(() => {
    if (!isTauri) return
    const events = ['agent-run-started', 'agent-run-status', 'agent-task-done', 'agent-task-error']
    const unsubs = events.map((ev) => listen(ev, () => void reload()))
    return () => {
      unsubs.forEach((p) => void p.then((fn) => fn()))
    }
  }, [reload])

  const openDetail = useCallback((run: RunItem) => {
    setDetail(run)
    getRunAssetPins(run.runId).then(setPins).catch(() => setPins([]))
    listRunHealth(run.runId).then(setHealth).catch(() => setHealth([]))
    listRunChanges(run.runId).then(setChanges).catch(() => setChanges([]))
    getRunCost(run.runId).then(setCost).catch(() => setCost(null))
    setChangeAction(null)
    setChangeError(null)
    // T5-c：判据在后端（`prepare_resume`），这里只取结论。
    // 只谈得上续跑的那两个终态才去读实体图——给一条 succeeded 的运行查"能不能续"
    // 是白跑一次磁盘读取，也会让文案区凭空多出一段没人会读的解释。
    if (RESUMABLE_STATUSES.includes(run.status)) {
      void invoke<RunResumeCheck>('check_run_resume', { runId: run.runId })
        .then(setResume)
        .catch(() => setResume(null))
    } else {
      setResume(null)
    }
  }, [])

  /**
   * 关抽屉要连带清掉两个附属区与三个弹窗的状态。弹窗尤其不能只关抽屉：
   * 否则画面没了、弹窗还浮着，点进去读的是上一轮运行的数据。
   */
  const closeDetail = useCallback(() => {
    setDetail(null)
    setHealth([])
    setChanges([])
    setCost(null)
    setChangeAction(null)
    setChangeError(null)
    setDefinition(null)
    setDefinitionMissing(null)
    setResume(null)
    setResuming(false)
  }, [])

  /**
   * T5-c 从断点继续：起一次**新**运行（台账记 resumed_from），已闭环的步骤不重跑。
   * 按钮只在后端说 `resumable` 时出现；不可续时这里给的是那一句原因，不是灰按钮
   * （沿用 T3-a「无快照就写文字不写灰按钮」的口径）。
   */
  const doResume = useCallback(async () => {
    if (!detail || !resume?.resumable || resuming) return
    setResuming(true)
    try {
      const newRun = await invoke<string>('resume_run', { runId: detail.runId })
      message.success(`已从断点继续，新运行 ${newRun}`)
      closeDetail()
      void reload()
    } catch (e) {
      message.error(`续跑失败：${e instanceof Error ? e.message : String(e)}`)
      setResuming(false)
    }
  }, [detail, resume, resuming, message, closeDetail, reload])

  /**
   * T3 一键回退：把该次运行开头那份快照还原回工作区。
   * 引擎在回退前会先给"当前状态"另存一份快照（`ws_snapshot::rollback_workspace` 自带），
   * 所以这一步本身也可再回退——但仍然是破坏性动作，走 danger 二次确认。
   */
  const doRollback = useCallback(async () => {
    if (!detail?.snapshotStamp || !detail.workspace) return
    setRollback({ busy: true })
    try {
      const text = await invoke<string>('ws_snapshot_restore', {
        agentId: detail.agentId,
        workspace: detail.workspace,
        stamp: detail.snapshotStamp,
      })
      message.success(text)
      setRollback(null)
      closeDetail()
      void reload()
    } catch (e) {
      // 失败要把原因留在脸上：回退是最容易留下半截状态的动作，一闪而过等于没告知
      setRollback({ busy: false })
      message.error(`回退失败：${e instanceof Error ? e.message : String(e)}`)
    }
  }, [detail, message, reload, closeDetail])

  /**
   * T3-b 撤销一块 / 把整个文件恢复到运行前。
   *
   * 两个动作的粒度不同，数据来源也不同：撤销块用的是台账里那份「改动前内容」，
   * 恢复整文件用的是 T3-a 绑定的整盘快照——后者还能救那些没进逐块清单的写入
   * （zip / 沙箱 / 插件），前者不会连带影响别的文件。
   * 成功后必须重查改动列表：撤销会写 `reverted=1`，不重查画面就停在「这块还能再撤一次」。
   */
  const doChangeAction = useCallback(async () => {
    if (!detail || !changeAction) return
    setChangeBusy(true)
    setChangeError(null)
    try {
      const text =
        changeAction.kind === 'revert'
          ? await revertChange(detail.runId, changeAction.change.seq)
          : await restoreFileToRunStart(detail.runId, changeAction.path)
      message.success(text)
      setChanges(await listRunChanges(detail.runId))
      setChangeAction(null)
    } catch (e) {
      setChangeError(e instanceof Error ? e.message : String(e))
    } finally {
      setChangeBusy(false)
    }
  }, [detail, changeAction, message])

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

  /** 逐块改动按文件分组（撤销与恢复都按文件说话，按调用顺序读不出"这个文件现在什么样"）。 */
  const fileGroups = useMemo(() => groupChangesByFile(changes), [changes])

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
        onClose={closeDetail}
      >
        {detail && (
          <div className="runs__detail">
            <Descriptions column={1} size="small" bordered>
              <Descriptions.Item label="状态">
                <Tag variant={STATUS_META[detail.status].variant}>
                  {STATUS_META[detail.status].label}
                </Tag>
              </Descriptions.Item>
              {/* v51（T5-c）：这一行是"接着哪一次跑的"。没有它就答不出
                  "这次为什么比上次多干了半步"——续跑算新一次运行，来源必须可见。 */}
              {detail.resumedFrom && (
                <Descriptions.Item label="续跑自">
                  <code>{detail.resumedFrom}</code>
                </Descriptions.Item>
              )}
              <Descriptions.Item label="角色">{agentLabel(detail)}</Descriptions.Item>
              <Descriptions.Item label="开始">{formatDateTime(detail.startedAt)}</Descriptions.Item>
              <Descriptions.Item label="耗时">{formatDuration(detail.wallMs)}</Descriptions.Item>
              <Descriptions.Item label="模型">{detail.llmModel ?? '未记录'}</Descriptions.Item>
              <Descriptions.Item label="工作区">
                {detail.workspace ?? '未指定'}
              </Descriptions.Item>
              {/*
                M2：本次绑定的工程与上一行的「工作区」并排是有意的——
                工程是角色授权清单里被选中的那一个，工作区是这一轮真正用的根目录。
                两者混成一个字段，就没法回答"那次是不是写脏了别的仓库"。
              */}
              <Descriptions.Item label="工程">
                {detail.projectName
                  ?? (detail.projectId ? `工程记录已删除（${detail.projectId}）` : '未绑定工程')}
              </Descriptions.Item>
              {/*
                T3 运行前快照。没快照也要如实写一行并说明原因——
                藏起来会让人以为"这次改动没法回退是我的问题"，而真实原因是那次运行没绑工作区。
              */}
              <Descriptions.Item label="运行前快照">
                {detail.snapshotStamp
                  ? `${detail.snapshotStamp}${
                      detail.snapshotFiles !== undefined
                        ? ` · ${detail.snapshotFiles} 个文件${
                            detail.snapshotBytes !== undefined
                              ? ` / ${snapshotBytes(detail.snapshotBytes)}`
                              : ''
                          }`
                        : ''
                    }`
                  : '无（未绑定工作区、快照失败，或这次运行早于 v48）'}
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
                {pins.map((p) => {
                  // M2：角色钉的 digest 从"16 位摘要"换成"版本号 v3"，点它就能取回那一版正文。
                  // M0 之前跑的运行记的是摘要（老账不回填，猜不出来就别装得像能）。
                  const rev = p.kind === 'role' ? /^v(\d+)$/.exec(p.digest ?? '')?.[1] : undefined
                  return (
                    <li key={`${p.kind}-${p.refId}`} className="runs__pin">
                      <span className="runs__pin-kind">{PIN_KIND_LABELS[p.kind] ?? p.kind}</span>
                      <span className="runs__pin-name">{p.refName || p.refId}</span>
                      {rev ? (
                        <button
                          type="button"
                          className="runs__pin-digest runs__pin-digest--link"
                          title="查看这一次运行所用版的角色定义"
                          onClick={() => void openDefinition(detail.agentId, Number(rev))}
                        >
                          <ScrollText size={12} />
                          {p.digest}
                        </button>
                      ) : (
                        p.digest && <code className="runs__pin-digest">{p.digest}</code>
                      )}
                    </li>
                  )
                })}
              </ul>
            )}

            {/*
              T2 活体回路：工程自己声明的"怎么算活着"这次跑出了什么。
              没声明过检查就不摆这一区——放个空壳会让人以为"跑过了、没问题"。
              "进程未跑成"与"退出码非 0"分开展示：前者是环境/命令本身有问题，
              后者是代码真的不绿，两者的下一步动作完全不同。
            */}
            {health.length > 0 && (
              <>
                <h4 className="runs__detail-sub">
                  <Activity size={14} />
                  活体检查（{health.filter((h) => h.passed).length}/{health.length} 通过）
                </h4>
                <ul className="runs__health">
                  {health.map((h) => (
                    <li key={h.seq} className={`runs__health-row${h.passed ? '' : ' is-failed'}`}>
                      <div className="runs__health-head">
                        <span className="runs__health-name">{h.name ?? h.kind}</span>
                        <span className="runs__health-state">
                          {h.timedOut
                            ? '超时被终止'
                            : h.exitCode === undefined
                              ? '进程未跑成'
                              : h.passed
                                ? `通过 · ${Math.round((h.durationMs ?? 0) / 1000)}s`
                                : `退出码 ${h.exitCode}`}
                        </span>
                      </div>
                      <code className="runs__health-cmd">{h.command}</code>
                      {h.failures.length > 0 && (
                        <ul className="runs__health-failures">
                          {h.failures.slice(0, 8).map((f, i) => (
                            <li key={`${f.file}-${f.line}-${i}`}>
                              <code>
                                {f.file}:{f.line}
                              </code>
                              <span>{f.message}</span>
                            </li>
                          ))}
                          {h.failures.length > 8 && (
                            <li className="runs__health-more">…另有 {h.failures.length - 8} 处</li>
                          )}
                        </ul>
                      )}
                      {!h.passed && h.summary && (
                        <p className="runs__health-summary">{h.summary}</p>
                      )}
                    </li>
                  ))}
                </ul>
              </>
            )}

            {/*
              T3-b 逐块改动：一行 = 一次工具调用，撤销把那次调用产生的块一起退掉，
              别的调用产生的块不动。这正是 T3-a 整盘快照补不上的那一档粒度——
              整盘只有"全留"和"全丢"两个选项，改坏 2 个写对 8 个时用户只能逐文件手工恢复。
            */}
            <h4 className="runs__detail-sub">
              <FileDiff size={14} />
              文件改动（{fileGroups.length} 个文件 · {changes.length} 处）
            </h4>
            {/*
              覆盖面文案是这一区的一部分，不是脚注：只列了 file_mutating 工具的改动，
              少了这句，"清单里没有"就会被读成"没改过"。
            */}
            <p className="runs__changes-scope">
              这里只列引擎<b>逐块记到</b>的改动。zip 解压、下载存盘、沙箱脚本与插件写的文件
              不进这份清单，所以「清单里没有」不等于「没改过」——那部分只能用整盘快照还原
              （下方「回退到这次运行之前」）。
            </p>
            {changes.length === 0 ? (
              <p className="runs__detail-empty">
                没有逐块改动记录：要么这轮确实没动文件，要么改动都来自上面那些不记块的工具。
              </p>
            ) : (
              <ul className="runs__files">
                {fileGroups.map((g) => (
                  <li key={g.path} className="runs__file">
                    <div className="runs__file-head">
                      <code className="runs__file-path" title={g.path}>
                        {g.path}
                      </code>
                      <span className="runs__file-nums">
                        +{g.changes.reduce((n, c) => n + (c.added ?? 0), 0)} /{' '}
                        -{g.changes.reduce((n, c) => n + (c.removed ?? 0), 0)}
                      </span>
                      {/*
                        没快照时不给灰按钮，在这一区顶上说一句为什么（与"运行前快照"那行同一判据）。
                      */}
                      {detail.snapshotStamp && (
                        <Button
                          variant="ghost"
                          size="sm"
                          onClick={() => setChangeAction({ kind: 'restore', path: g.path })}
                        >
                          <RotateCcw size={12} />
                          恢复该文件到运行前
                        </Button>
                      )}
                    </div>
                    <ul className="runs__changes">
                      {g.changes.map((c) => (
                        <li
                          key={c.seq}
                          className={`runs__change${c.reverted ? ' is-reverted' : ''}`}
                        >
                          <div className="runs__change-head">
                            <span className="runs__change-who">
                              第 {c.seq} 处 · {c.tool}
                              {c.op ? ` · ${CHANGE_OP_LABELS[c.op] ?? c.op}` : ''}
                            </span>
                            <span className="runs__change-nums">
                              {c.added === undefined && c.removed === undefined
                                ? '未记录行数'
                                : `+${c.added ?? 0} / -${c.removed ?? 0}`}
                            </span>
                            {!c.blocked && (
                              <Button
                                variant="ghost"
                                size="sm"
                                danger
                                onClick={() => setChangeAction({ kind: 'revert', change: c })}
                              >
                                <RotateCcw size={12} />
                                撤销这一处
                              </Button>
                            )}
                          </div>
                          {c.blocked && <p className="runs__change-note">{c.blocked}</p>}
                          {c.hunks?.map((h, i) => (
                            <details
                              key={`${h.oldStart}-${h.newStart}-${i}`}
                              className="runs__hunk"
                            >
                              <summary>{hunkLabel(h)}</summary>
                              <div className="runs__hunk-body">
                                {h.old.map((l, j) => (
                                  <div key={`d${j}`} className="runs__hunk-line is-del">
                                    <span className="runs__hunk-sign">-</span>
                                    <span className="runs__hunk-text">{hunkLineText(l)}</span>
                                  </div>
                                ))}
                                {h.new.map((l, j) => (
                                  <div key={`a${j}`} className="runs__hunk-line is-add">
                                    <span className="runs__hunk-sign">+</span>
                                    <span className="runs__hunk-text">{hunkLineText(l)}</span>
                                  </div>
                                ))}
                              </div>
                            </details>
                          ))}
                        </li>
                      ))}
                    </ul>
                  </li>
                ))}
              </ul>
            )}
            {!detail.snapshotStamp && changes.length > 0 && (
              <p className="runs__changes-scope">
                这次运行没有整盘快照，所以只能逐块撤销，做不到「把某个文件整个退回运行前」。
              </p>
            )}

            {/*
              T3-c 成本与耗时归因：把"这轮 1.2 万 token 是谁花的"从猜变成读。
              数据全在 agent_run_trace.events_json 里，只是没人算——这一区不加任何写路径。
              没有归档轨迹的运行（卡住/被杀）压根没有 trace 行，所以这里说"无法逐步归因"，
              而不是摆一张全 0 的表——那会被读成"这次运行没花钱"。
            */}
            <h4 className="runs__detail-sub">
              <Gauge size={14} />
              成本与耗时归因
            </h4>
            {cost === null ? (
              <p className="runs__detail-empty">
                {detail.tracePersisted
                  ? '轨迹已归档但读不出事件，无法逐步归因。'
                  : '这次运行没有归档轨迹（进程在终态前就没了），无法逐步归因；整轮总数仍见上面的 token 行。'}
              </p>
            ) : (
              <>
                <ul className="runs__cost">
                  {cost.steps.map((s) => (
                    <li key={s.step} className="runs__cost-row">
                      <span className="runs__cost-step">
                        步骤 {s.step}
                        {s.total ? `/${s.total}` : ''}
                      </span>
                      <span className="runs__cost-title" title={s.title}>
                        {s.title ?? '（事件里没带步骤名）'}
                      </span>
                      <span className="runs__cost-nums">
                        输入 {s.promptTokens.toLocaleString()} / 输出 {s.completionTokens.toLocaleString()}
                        {s.wallMs === undefined
                          ? ' · 耗时未闭合'
                          : ` · 墙钟 ${formatDuration(s.wallMs)}`}
                        {s.toolMs > 0 ? ` · 工具 ${formatDuration(s.toolMs)}` : ''}
                        {s.toolUnexecuted > 0 ? ` · ${s.toolUnexecuted} 次未执行` : ''}
                        {/* 报了 0 和没报是两句话：前者是"缓存机制在但没命中"，后者是"这个网关不透传" */}
                        {s.cachedPromptTokens !== undefined
                          ? ` · 命中缓存 ${s.cachedPromptTokens.toLocaleString()}`
                          : ''}
                      </span>
                    </li>
                  ))}
                  {cost.outside.promptTokens > 0 && (
                    <li className="runs__cost-row is-muted">
                      <span className="runs__cost-step">—</span>
                      <span className="runs__cost-title">步骤之外（间隙直答，或未走计划的会话）</span>
                      <span className="runs__cost-nums">
                        输入 {cost.outside.promptTokens.toLocaleString()} / 输出{' '}
                        {cost.outside.completionTokens.toLocaleString()}
                      </span>
                    </li>
                  )}
                  {/*
                    第三桶是"记账减去所有逐次用量事件"。它不是凑数：引擎的规划与意图分类
                    调用**根本不发 agent-llm-usage 事件**，实测一笔 1 步任务里它占 ~2900 token
                    （整轮的 23%）。把它藏进步骤里，"哪一步最贵"这个答案就整体跑偏。
                  */}
                  {cost.unrecordedPromptTokens !== 0 && (
                    <li className="runs__cost-row is-muted">
                      <span className="runs__cost-step">—</span>
                      <span className="runs__cost-title">
                        规划与意图（引擎不给这些调用发逐次用量事件）
                      </span>
                      <span className="runs__cost-nums">
                        输入 {cost.unrecordedPromptTokens.toLocaleString()} / 输出{' '}
                        {cost.unrecordedCompletionTokens.toLocaleString()}
                      </span>
                    </li>
                  )}
                  {cost.steps.length === 0 && cost.outside.llmCalls === 0 && (
                    <li className="runs__cost-row is-muted">
                      <span className="runs__cost-step">—</span>
                      <span className="runs__cost-title">
                        整轮只有一次调用，且它没发逐次用量事件（多半是规划阶段就停了）
                      </span>
                      <span className="runs__cost-nums">
                        输入 {cost.totalPromptTokens.toLocaleString()}
                      </span>
                    </li>
                  )}
                </ul>
                {cost.machineStateCommands.length > 0 && (
                  /*
                    B02·F-T6-01（用户 12-04 决策：改机器状态的命令照常执行但必须留痕）。
                    这行不是装饰：用户复核"它到底在我机器上干了什么"时，这里就是那本账——
                    装过的包、改过的服务/注册表，一条一个命令原文（已按发生顺序去重）。
                  */
                  <div className="runs__machine-state">
                    <h4 className="runs__detail-sub">
                      <Gauge size={14} />
                      改了机器状态的命令（{cost.machineStateCommands.length} 条）
                    </h4>
                    <ul className="runs__cost">
                      {cost.machineStateCommands.map((cmd) => (
                        <li key={cmd} className="runs__cost-row is-muted">
                          <span className="runs__cost-step">⚙</span>
                          <span className="runs__cost-title" title={cmd}>
                            <code>{cmd}</code>
                          </span>
                        </li>
                      ))}
                    </ul>
                  </div>
                )}
                {/*
                  对账行说的是三条**互相独立**的判据，不是一句恒等式。
                  第一版这里写的是"三桶相加=记账"，可第三桶本来就是减法来的——
                  那等式永远成立，写出来等于给自己发了个假通行证（已删）。
                */}
                <p className={`runs__cost-sum${cost.reconciles ? '' : ' is-failed'}`}>
                  {cost.reconciles
                    ? `对账三条全过：逐次用量合计 ≤ 记账 ✓；终态事件报的总数与记账一致${cost.checks.ledgerMatchesTaskDone === undefined ? '（这轮没走到终态事件，无从比对）' : ' ✓'}；步骤墙钟合计 ${formatDuration(cost.stepsWallMs)} 不超过整轮 ${formatDuration(detail.wallMs)} ✓`
                    : `对账不成立：${Object.entries(cost.checks)
                        .filter(([, v]) => v === false)
                        .map(([k]) => COST_CHECK_LABELS[k] ?? k)
                        .join('；')}——说明事件流里有这套口径没建模的东西，别把差额凑进某一步。`}
                </p>
                {/*
                  T4-a 的判定行 + §5.8 的三态订正（B14 步 4）：
                  "没报这个字段" / "报了但全是 0" / "报了且命中" 是三个不同结论，
                  原方案只写了两个——因为当时假设 Anthropic 分支永远落"没报"，
                  而网关实测（CLI 方案 §1.3b）回了 cache_read_input_tokens: 0。
                  文案出口在 run-cost.ts::cacheVerdictText，判据有单测，这里只负责渲染。
                */}
                <p className="runs__cost-cache">{cacheVerdictText(cost, runProtocol)}</p>
                {cost.unrecordedPromptTokens > 0 && (
                  <p className="runs__cost-note">
                    记账比逐次用量事件多 {cost.unrecordedPromptTokens.toLocaleString()} token：
                    那是规划与意图分类阶段的调用，引擎不给它们发逐次用量事件，只能由减法得出。
                  </p>
                )}
              </>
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
              {/* T3 一键回退：只有这份运行真有快照时才给按钮（灰按钮不如一句"无快照"） */}
              {detail.snapshotStamp && detail.workspace && (
                <Button
                  variant="soft"
                  size="sm"
                  danger
                  onClick={() => setRollback({ busy: false })}
                >
                  <RotateCcw size={14} />
                  回退到这次运行之前
                </Button>
              )}
              {/*
                T5-c 从断点继续。三条纪律：
                 ① 判据来自后端 `prepare_resume`，前端不按 status 自己猜"应该能续"；
                 ② 不可续时**写文字不写灰按钮**（T3-a 的口径）——灰按钮只让人反复点，
                    而"为什么续不了"本身就是这一屏要回答的问题；
                 ③ 已经有下一次接过了，就给那条的链接，不再开第二条平行分支。
              */}
              {resume?.resumable && (
                <Button
                  variant="soft"
                  size="sm"
                  disabled={resuming}
                  onClick={() => void doResume()}
                >
                  <Play size={14} />
                  {resuming ? '正在接上…' : '从断点继续'}
                </Button>
              )}
              {/* 关闭并重查（既有出口，位置排在续跑之后：先看能不能接上，再关窗） */}
              <Button
                variant="ghost"
                size="sm"
                onClick={() => {
                  closeDetail()
                  void reload()
                }}
              >
                <CircleStop size={14} />
                关闭并重查
              </Button>
            </div>
            {resume && !resume.resumable && (
              <p className="runs__cost-note">
                <strong>这次中断续不了</strong>
                {resume.blockedDetail ? `：${resume.blockedDetail}` : `：${resumeBlockLabel(resume.blockedBy)}`}
                {resume.blockedBy === 'already_resumed' && resume.resumedBy && (
                  <>
                    （已接过去的那条运行：<code>{resume.resumedBy}</code>）
                  </>
                )}
              </p>
            )}
          </div>
        )}
      </Drawer>

      {/*
        M2 的验收面：给定一次历史运行，能答出「当时那个角色是怎么配的」。
        取的是 agent_definition_revision 里那一版的聚合文档（身份 / 任务与产物 / 门禁 / 能力引用），
        不是当前角色——当前角色改过多少次都不影响这里读回来的内容。
      */}
      <Modal
        open={definition !== null || definitionMissing !== null}
        onOpenChange={(open) => {
          if (!open) {
            setDefinition(null)
            setDefinitionMissing(null)
          }
        }}
        width={760}
        title={
          definitionMissing !== null
            ? `角色定义 v${definitionMissing} 取不到正文`
            : `角色定义 v${definition?.revision} · ${detail?.agentName ?? detail?.agentId ?? ''}`
        }
      >
        {definitionMissing !== null && (
          <p className="runs__definition-missing">
            库里没有 v{definitionMissing} 这一版的正文。M2 之前的运行钉的是 16
            位正文摘要（只能判「变没变」，答不出「那一版写了什么」），
            版本正文是从这次升级之后开始记录的，旧账不做回填。
          </p>
        )}
        {definitionLoading && definition === null && (
          <p className="runs__definition-missing">读取中…</p>
        )}
        {definition && (
          <div className="runs__definition-body">
            <MarkdownRenderer content={definition.text} />
          </div>
        )}
      </Modal>

      {/*
        T3 回退的二次确认。写清三件事，少一件都算没告知：
        ① 覆盖的是哪个目录；② 会覆盖掉多少东西（现在工作区里那次运行之后的改动会没）；
        ③ 引擎会先给当前状态另存一份快照，所以回退本身还能再回退。
      */}
      <Modal
        open={!!rollback && !!detail}
        onOpenChange={(o) => {
          if (!o && !rollback?.busy) setRollback(null)
        }}
        width={620}
        okDanger
        onOk={() => void doRollback()}
        okText="确认回退"
        cancelText="取消"
        confirmLoading={rollback?.busy ?? false}
        title="回退工作区到这次运行之前？"
      >
        {detail && (
          <div className="runs__rollback">
            <p>
              目标目录：<code>{detail.workspace}</code>
            </p>
            <p>
              用快照：<code>{detail.snapshotStamp}</code>
              {detail.snapshotFiles !== undefined ? `（${detail.snapshotFiles} 个文件）` : ''}
            </p>
            <p className="runs__rollback-warn">
              这会<b>覆盖该目录下的业务文件</b>，包括这次运行之后你或别的运行改过的内容
              （引擎内部区 <code>.wd_mem</code> 不动）。
            </p>
            <p className="runs__rollback-note">
              回退前引擎会自动给"当前状态"另存一份快照，所以这一步做错了还能再退回来。
            </p>
          </div>
        )}
      </Modal>

      {/*
        T3-b 撤销的二次确认。两个动作都会写用户的文件，所以都要确认；
        被引擎拒绝时（行漂移、清单外改过）原因留在框里，不关窗不闪 toast——
        那类信息要读完才知道下一步做什么。
      */}
      <Modal
        open={!!changeAction && !!detail}
        onOpenChange={(o) => {
          if (!o && !changeBusy) {
            setChangeAction(null)
            setChangeError(null)
          }
        }}
        width={620}
        okDanger
        onOk={() => void doChangeAction()}
        okText={changeAction?.kind === 'revert' ? '确认撤销这一处' : '确认恢复该文件'}
        cancelText="取消"
        confirmLoading={changeBusy}
        title={
          changeAction?.kind === 'revert'
            ? `撤销第 ${changeAction.change.seq} 处改动？`
            : '把该文件恢复到这次运行之前？'
        }
      >
        {detail && changeAction && (
          <div className="runs__change-confirm">
            {changeAction.kind === 'revert' ? (
              <>
                <p>
                  文件：<code>{changeAction.change.path}</code>
                </p>
                <p>
                  第 {changeAction.change.seq} 处 · {changeAction.change.tool}
                  {changeAction.change.op
                    ? ` · ${CHANGE_OP_LABELS[changeAction.change.op] ?? changeAction.change.op}`
                    : ''}
                  {' · '}
                  {changeAction.change.hunks?.length ?? 0} 块
                </p>
                <p className="runs__change-confirm-warn">
                  引擎会把这一次调用改的 {changeAction.change.hunks?.length ?? 0} 块内容写回改动前，
                  <b>同一次运行里别处的改动不受影响</b>。
                  {changeAction.change.created && ' 这一处新建了该文件，撤销后文件会被删掉而不是留成空文件。'}
                </p>
                <p className="runs__rollback-note">
                  若这个文件在这次改动之后还被改过、或你在引擎之外动过它，引擎会拒绝并说明原因，
                  不会猜着写。
                </p>
              </>
            ) : (
              <>
                <p>
                  文件：<code>{changeAction.path}</code>
                </p>
                <p>
                  取运行前快照：<code>{detail.snapshotStamp}</code>
                  {detail.snapshotFiles !== undefined ? `（${detail.snapshotFiles} 个文件）` : ''}
                </p>
                <p className="runs__change-confirm-warn">
                  只覆盖<b>这一个文件</b>，工作区别的东西不动。
                  快照里没有这个路径 ⇒ 说明它在本次运行开始前并不存在 ⇒ 会删除当前这一份。
                </p>
                <p className="runs__rollback-note">
                  该文件在本次运行里的全部改动会一并标记为已撤销（防止再对同一文件按块撤销）。
                </p>
              </>
            )}
            {changeError && (
              <div className="runs__change-error">
                <b>引擎拒绝执行：</b>
                {changeError}
              </div>
            )}
          </div>
        )}
      </Modal>
    </div>
  )
}
