/**
 * 运行的成本与耗时归因（AgentStudio 升级 T3-c）——**纯读侧**。
 *
 * 回答的是那一屏上一直答不出来的问题：**哪一步烧了多少**。
 * `agent_run` 只有整轮总数（`prompt_tokens` / `completion_tokens`），
 * 于是"这次 1.2 万 token 是谁花的"只能靠猜；而逐次调用的账**早就在事件流里**
 * （`agent_run_trace.events_json`），只是没人算。方案 C.2 对这一条的要求原话是
 * "数据已在，只是没人算——不要为此新增写路径"，本文件因此一行写都不加。
 *
 * ## 三桶恒等，不是"约等于"
 *
 * 方案给的判据写的是「各步 token 之和 **≈** `agent_run.prompt_tokens`」。
 * 真机核过 21 条轨迹后这条**是错的**，而且错得系统：`agent-llm-usage` 事件只覆盖
 * ReAct 循环里的调用，**规划与意图分类那两次调用不发这个事件**（它们只发
 * `agent-token-update`，而那个字段是"阶段性累计"、中途会归零，不能拿来求和）。
 * 实测差额稳定在 ~2900 token，14/21 条运行 `sum(usage) < 记账`，0 条大于。
 * 一个 1 步的小任务，规划就占了 23%——把它藏起来会让"哪一步最贵"这个答案整体跑偏。
 *
 * 所以本聚合器给的是**恒等式**而不是近似：
 *
 * ```
 *   Σ(各步 prompt) + Σ(落在步骤窗口之外的 prompt) + (记账 − Σ所有 usage 事件)
 *     = agent_run.prompt_tokens
 * ```
 *
 * 第三项就是"不发 usage 事件的调用"（规划 / 意图分类），由减法得到，天然精确。
 * `reconciles` 为 false 说明事件流里有我们没建模的东西，**这时候要让它响，
 * 而不是把差额塞进某一步把它抹平**。
 *
 * ## 步骤归属怎么做
 *
 * `agent-llm-usage` 没有步骤字段，所以按事件顺序走一遍：`step_started` 打开当前步、
 * `step_finished` / `step_blocked` 关闭它，落在打开区间里的调用归这一步。
 * 重试（`step_retrying` / 再次 `step_started`）会把同一序号的多段墙钟**累加**起来，
 * 而不是覆盖——那正是"这一步为什么这么慢"要看的东西。
 * 工具耗时不用推：`tool_finished` 自带 `step.step` 与 `durationMs`，直接取。
 */
import { isTauri } from '@/core/config'
import { getDb } from '@/core/db/SqlService'
import type { ApiProtocol } from '@/core/file/model-file'

/** 轨迹里的一条事件（`agent_run_trace.events_json` 的元素形状）。导出给单测构造事件用。 */
export interface TraceEvent {
  event?: string
  payload?: {
    type?: string
    promptTokens?: number
    completionTokens?: number
    /**
     * 网关报的命中缓存的 prompt token 数（T4-a 起由 Rust 侧透传）。
     * `undefined` = 这个网关不透传该字段；`0` = 透传了但这次没命中。
     * **两者必须分开**：聚合网关到底有没有在做自动前缀缓存，全靠这个区分判定，
     * 塌成一个数就会把"没报"读成"没命中"，结论正好相反。
     */
    cachedTokens?: number | null
    plan?: { step?: number; total?: number; title?: string; status?: string }
    step?: { step?: number; durationMs?: number; status?: string; toolName?: string }
    /** `machine_state_command` 事件携带的命令原文（B02·F-T6-01）。 */
    message?: string
  }
  ts_ms?: number
}

/** 一个计划步骤烧掉的东西。 */
export interface RunCostStep {
  step: number
  title?: string
  /** 计划总步数（来自 `plan.total`），用来识别"只跑了 1/5 步就断了"。 */
  total?: number
  /**
   * 该步墙钟毫秒（多段重试累加）。`undefined` = 这一步没有开始/结束事件对，
   * 典型是纯直答的运行或事件流被截断——**填 0 会被读成"这步没花时间"**。
   */
  wallMs?: number
  llmCalls: number
  promptTokens: number
  completionTokens: number
  toolCalls: number
  /** 工具真正执行耗时之和。 */
  toolMs: number
  /** 没有 `durationMs` 的工具调用数：审批跳过 / 拒绝 / 超时 / 未执行，它们本来就没跑。 */
  toolUnexecuted: number
  /**
   * 这一步里网关报过缓存命中的那些调用，命中了多少 prompt token。
   * `undefined` = 这一步的所有调用都没报（不是"命中 0"）。
   */
  cachedPromptTokens?: number
  /** 这一步报过缓存的调用次数（用于区分"报了 0"与"整步都没报"）。 */
  cachedReportedCalls: number
}

/** 一次运行的成本归因。 */
export interface RunCost {
  steps: RunCostStep[]
  /**
   * 落在任何步骤区间之外的调用与工具（步骤间隙的直接回答、未走计划的自由会话）。
   * 自由会话没有 `step_started`，它的工具耗时只能落这里——所以这一桶也要带工具字段，
   * 否则那部分时间从整张账上掉下去。
   */
  outside: {
    llmCalls: number
    promptTokens: number
    completionTokens: number
    toolCalls: number
    toolMs: number
    toolUnexecuted: number
    cachedPromptTokens?: number
    cachedReportedCalls: number
  }
  /**
   * 整轮由网关报出的缓存命中 prompt token 合计。
   * `undefined` = **这个网关一次都没透传 `prompt_tokens_details`**——
   * 这就是 T4-a 要的判定结果：聚合网关（api.apiget.store）没有在做自动前缀缓存，
   * 稳定前缀的收益只能靠它以后开始透传、或换显式缓存参数去拿。
   * 注意这与"报了但都是 0"不同，后者说明缓存机制存在但没命中。
   */
  cachedPromptTotal?: number
  /**
   * 网关**报了这个字段**的调用次数（含报 0 的）。
   * 与 `cachedHitCalls` 必须分开：44 次都报、其中只有 30 次真命中，
   * 说成"覆盖 44/44 次"会被读成"44 次都命中了"——这是我自己写错过的一版文案。
   */
  cachedReportedCalls: number
  /** 真命中的调用次数（`cachedTokens > 0`）。 */
  cachedHitCalls: number
  /**
   * 记账减去所有 `agent-llm-usage` 事件 = **不发这个事件的调用**合计
   * （规划、意图分类）。由减法得出，所以它本身不构成校验；
   * 负数才是异常信号（见 `attributionComplete` / `ledgerAgreesWithEvents`）。
   */
  unrecordedPromptTokens: number
  unrecordedCompletionTokens: number
  totalPromptTokens: number
  totalCompletionTokens: number
  /** 有 usage 事件的调用次数。 */
  recordedCalls: number
  /** Σ各步墙钟（判据④ 的左半边，UI 也要显示"步骤合计占整轮多少"）。 */
  stepsWallMs: number
  /**
   * 事件流终态自己报的总数（`agent-task-done` / `agent-task-error` 带的）。
   * `undefined` = 这轮没走到终态事件（崩了或被杀），无从比对。
   */
  eventTotals?: { promptTokens: number; completionTokens: number }
  /**
   * 三个**各自独立**的对账判据。每条都必须是两个不同来源算出来的比对，
   * 否则就是恒真式、比没有更坏（本文件第一版写过一条恒真的"三桶相加=记账"，
   * 因为第三桶是减法得来的——已删）。
   *
   * ① `usageWithinLedger`：Σ(usage 事件) 不得超过 `agent_run` 记账。
   *    超了 = 同一笔被数了两遍，或台账根本没更新。
   * ② `ledgerMatchesTaskDone`：台账记账 vs 终态事件带的总数——两个独立写入点。
   *    没有终态事件时为 `undefined`（无从比对，不算失败）。
   * ③ `wallWithinRun`：Σ(各步墙钟) 不得超过 run 自己的墙钟——物理上不该超，
   *    超了说明步骤区间被算重了（重试累加写错成嵌套累加）。
   *
   * 曾经还有第四条"`agent-token-update` 累计值 vs Σ usage 事件"，**已删并留此说明**：
   * 那个事件是分段累计值，取消路径上还会再发一条 `p=0 c=0`。实锤样本
   * `run-1796204407631-2`（用户取消）：规划发 2900、取消时发 0，而 usage 事件一条都没有——
   * 拿它当校验源会在一条**正常被取消**的运行上报假红。假红的门禁比没门禁更坏，
   * 也别让下一个人再把它当可靠总数用。
   */
  checks: {
    usageWithinLedger: boolean
    ledgerMatchesTaskDone?: boolean
    wallWithinRun: boolean
  }
  /** 上面任何一条为 false 就整体不成立。UI 要显式说哪条没过，不能只报"对不上"。 */
  reconciles: boolean
  /**
   * 这次运行改过机器状态的命令清单（B02·F-T6-01：pip install / reg add / schtasks 等，
   * 按 `machine_state_command` 事件聚合，按发生顺序去重）。
   * 空数组 = 这次运行没改过机器状态——不是"读不出事件"，
   * 后者整份 cost 都拿不到。
   */
  machineStateCommands: string[]
}

const emptyBucket = () => ({
  llmCalls: 0,
  promptTokens: 0,
  completionTokens: 0,
  toolCalls: 0,
  toolMs: 0,
  toolUnexecuted: 0,
  cachedPromptTokens: undefined as number | undefined,
  cachedReportedCalls: 0,
  wallMs: undefined as number | undefined,
  title: undefined as string | undefined,
  total: undefined as number | undefined,
})

/**
 * 把事件流聚合成归因结果。纯函数：单测直接喂构造事件，真机喂真轨迹。
 *
 * 事件必须按 `ts_ms` 升序进来——库里存的就是发射顺序，但为防上游改动，
 * 这里排一次序（成本 O(n log n)，n 是几百条，无所谓）。
 */
export function aggregateRunCost(
  events: TraceEvent[],
  totals: { promptTokens: number; completionTokens: number; wallMs?: number },
): RunCost {
  const ordered = [...events].sort((a, b) => (a.ts_ms ?? 0) - (b.ts_ms ?? 0))
  const buckets = new Map<number, ReturnType<typeof emptyBucket>>()
  const outside = emptyBucket()
  const bucket = (n: number) => {
    let b = buckets.get(n)
    if (!b) {
      b = emptyBucket()
      buckets.set(n, b)
    }
    return b
  }

  let open: { step: number; openedAt: number } | null = null
  const close = (atTs: number) => {
    if (!open) return
    const b = bucket(open.step)
    const span = Math.max(0, atTs - open.openedAt)
    b.wallMs = (b.wallMs ?? 0) + span
    open = null
  }

  let usagePrompt = 0
  let usageCompletion = 0
  let recordedCalls = 0
  // 缓存命中单独两条计数：`cachedCalls === 0` 表示这个网关一次都没透传该字段，
  // 与 `cachedPrompt === 0 && cachedCalls > 0`（透传了但从未命中）是两个不同结论。
  let cachedPrompt = 0
  let cachedCalls = 0
  let cachedHitCalls = 0

  for (const e of ordered) {
    const p = e.payload ?? {}
    const ts = e.ts_ms ?? 0
    switch (p.type) {
      case 'step_started':
        // 上一步没等到 finished 就来了新的 started（被阻断 / 失败 / 重试）：
        // 先按现在时刻关掉，否则那一段墙钟会凭空消失。
        close(ts)
        if (p.plan?.step !== undefined) {
          open = { step: p.plan.step, openedAt: ts }
          const b = bucket(p.plan.step)
          if (p.plan.title) b.title = p.plan.title
          if (p.plan.total !== undefined) b.total = p.plan.total
        }
        break
      case 'step_finished':
      case 'step_blocked':
        close(ts)
        break
      case 'tool_finished': {
        // 工具耗时不用推：事件自带归属。没有 step 序号的（自由会话）归到 outside，
        // 否则这一步的工具时间会从整张账上掉下去。
        const s = p.step
        const b = s?.step !== undefined ? bucket(s.step) : outside
        b.toolCalls += 1
        if (s?.durationMs !== undefined) b.toolMs += s.durationMs
        else b.toolUnexecuted += 1
        break
      }
      default:
        break
    }
    if (e.event === 'agent-llm-usage') {
      const b = open ? bucket(open.step) : outside
      b.llmCalls += 1
      b.promptTokens += p.promptTokens ?? 0
      b.completionTokens += p.completionTokens ?? 0
      usagePrompt += p.promptTokens ?? 0
      usageCompletion += p.completionTokens ?? 0
      recordedCalls += 1
      // 只有网关真报了才累加：`0` 要计入（说明缓存机制存在但没命中），
      // `undefined`/`null` 不能当成 0 计进合计——那会把"没透传"伪装成"没命中"。
      if (typeof p.cachedTokens === 'number') {
        b.cachedPromptTokens = (b.cachedPromptTokens ?? 0) + p.cachedTokens
        b.cachedReportedCalls += 1
        cachedPrompt += p.cachedTokens
        cachedCalls += 1
        if (p.cachedTokens > 0) cachedHitCalls += 1
      }
    }
    if (e.event === 'agent-task-done' || e.event === 'agent-task-error') close(ts)
  }
  // 走到头还开着（进程被杀 / 事件流截断）：不给它编一个结束时刻，wallMs 留 undefined。

  const steps = [...buckets.entries()]
    .sort((a, b) => a[0] - b[0])
    .map(([step, b]) => ({
      step,
      title: b.title,
      total: b.total,
      wallMs: b.wallMs,
      llmCalls: b.llmCalls,
      promptTokens: b.promptTokens,
      completionTokens: b.completionTokens,
      toolCalls: b.toolCalls,
      toolMs: b.toolMs,
      toolUnexecuted: b.toolUnexecuted,
      cachedPromptTokens: b.cachedPromptTokens,
      cachedReportedCalls: b.cachedReportedCalls,
    }))

  const unrecordedPromptTokens = totals.promptTokens - usagePrompt
  const unrecordedCompletionTokens = totals.completionTokens - usageCompletion

  // 判据②：台账 vs 终态事件带的总数（两个独立写入点）
  const done = [...ordered]
    .reverse()
    .find((e) => e.event === 'agent-task-done' || e.event === 'agent-task-error')
  const eventTotals =
    done?.payload?.promptTokens !== undefined
      ? {
          promptTokens: done.payload.promptTokens ?? 0,
          completionTokens: done.payload.completionTokens ?? 0,
        }
      : undefined
  const ledgerMatchesTaskDone = eventTotals
    ? eventTotals.promptTokens === totals.promptTokens &&
      eventTotals.completionTokens === totals.completionTokens
    : undefined

  // 判据③：Σ各步墙钟 不该超过 run 自己的墙钟
  const stepsWallMs = steps.reduce((a, s) => a + (s.wallMs ?? 0), 0)
  const wallWithinRun =
    totals.wallMs === undefined ? true : stepsWallMs <= totals.wallMs + 1000

  // B02·F-T6-01：机器状态命令清单（按发生顺序去重；`pip install pytest` 连跑 3 次
  // 记 1 条——运行档案要的是"装过什么"，不是"跑了几遍"）。
  const machineStateCommands: string[] = []
  for (const e of ordered) {
    if (e.payload?.type === 'machine_state_command') {
      const cmd = (e.payload.message as string | undefined)?.trim()
      if (cmd && !machineStateCommands.includes(cmd)) machineStateCommands.push(cmd)
    }
  }

  const checks = {
    usageWithinLedger: unrecordedPromptTokens >= 0 && unrecordedCompletionTokens >= 0,
    ledgerMatchesTaskDone,
    wallWithinRun,
  }
  return {
    steps,
    outside: {
      llmCalls: outside.llmCalls,
      promptTokens: outside.promptTokens,
      completionTokens: outside.completionTokens,
      toolCalls: outside.toolCalls,
      toolMs: outside.toolMs,
      toolUnexecuted: outside.toolUnexecuted,
      cachedPromptTokens: outside.cachedPromptTokens,
      cachedReportedCalls: outside.cachedReportedCalls,
    },
    cachedPromptTotal: cachedCalls > 0 ? cachedPrompt : undefined,
    cachedReportedCalls: cachedCalls,
    cachedHitCalls,
    unrecordedPromptTokens,
    unrecordedCompletionTokens,
    totalPromptTokens: totals.promptTokens,
    totalCompletionTokens: totals.completionTokens,
    stepsWallMs,
    recordedCalls,
    eventTotals,
    checks,
    reconciles: !Object.values(checks).includes(false),
    machineStateCommands,
  }
}

/**
 * 取一次运行的成本归因。
 *
 * 读两张表是必须的：总数在 `agent_run`（台账，权威），明细在 `agent_run_trace.events_json`。
 * 没有轨迹的运行（卡住 / 崩了 / 还没归档）返回 null——调用方显示"无轨迹"，
 * 不要显示一个"全 0"的归因表，那会被读成"这次运行没花钱"。
 */
export async function getRunCost(runId: string): Promise<RunCost | null> {
  if (!isTauri || !runId) return null
  const db = await getDb()
  const rows = await db.select<
    Array<{
      prompt_tokens: number
      completion_tokens: number
      started_at: number
      finished_at: number | null
      events_json: string | null
    }>
  >(
    `SELECT r.prompt_tokens, r.completion_tokens, r.started_at, r.finished_at, t.events_json
     FROM agent_run r LEFT JOIN agent_run_trace t ON t.run_id = r.run_id
     WHERE r.run_id = ?`,
    [runId],
  )
  const row = rows[0]
  if (!row || !row.events_json) return null
  let events: TraceEvent[]
  try {
    const parsed: unknown = JSON.parse(row.events_json)
    events = Array.isArray(parsed) ? (parsed as TraceEvent[]) : []
  } catch {
    return null
  }
  return aggregateRunCost(events, {
    promptTokens: row.prompt_tokens,
    completionTokens: row.completion_tokens,
    // 没结束的运行按当前时刻算——判据④ 要比的是"步骤合计不超过整轮"，
    // 用旧 finished_at 会把还在跑的运行算成超支。
    wallMs: Math.max(0, (row.finished_at ?? Date.now()) - row.started_at),
  })
}

/* ─────────────── 缓存格判据（API 直连方案 §5.8 · B14 步 4）─────────────── */

/** 缓存格"报没报 / 报了几"三态判据所需字段（不依赖整张 RunCost，便于单测）。 */
export type CacheVerdictInput = Pick<
  RunCost,
  | 'cachedPromptTotal'
  | 'cachedReportedCalls'
  | 'cachedHitCalls'
  | 'recordedCalls'
  | 'totalPromptTokens'
>

/**
 * 运行成本页那一行缓存判据文案的**唯一出口**（§5.8）。
 *
 * 为什么从 JSX 里搬出来做成纯函数：网关实测（12-07 19:4x，CLI 方案 §1.3b）回了
 * `usage.cache_read_input_tokens: 0`。按 `read_usage` 的 Option 纪律那是 `Some(0)`，
 * 于是原方案那句"Anthropic 分支无 cache_control → 天然落『网关未报』一格、判据不改"**不成立**：
 * UI 会显示 0，而用户会读成"网关坏了"。判据因此改成三态，每态一句不同的话——
 * 三态要真可分辨，所以三种输入给出的文案两两不同（单测钉住，反例必须能给不同答案）。
 *
 * @param protocol 该运行实际生效的接口协议；未知（旧数据 / 模型已删 / 同名多条对不上）时
 *                 不加归因句，只陈述这一轮自己的事实，不替厂商行为背书。
 */
export function cacheVerdictText(cost: CacheVerdictInput, protocol?: ApiProtocol): string {
  const base =
    cost.cachedPromptTotal === undefined
      ? `网关未在响应里报缓存命中（${cost.recordedCalls} 次逐次用量事件都没有 prompt_tokens_details 字段）——本轮无法证明前缀有没有被复用。`
      : cost.cachedPromptTotal === 0
        ? `网关报了缓存字段但整轮命中 0 token（${cost.cachedReportedCalls} 次调用都报 0）——缓存机制存在、前缀还没吃到它，属可修一侧。`
        : `网关报出缓存命中 ${cost.cachedPromptTotal.toLocaleString()} token，占整轮输入的 ${(
            (cost.cachedPromptTotal / cost.totalPromptTokens) *
            100
          ).toFixed(0)}%` +
          `——${cost.cachedReportedCalls} 次调用报了这个字段，其中 ${cost.cachedHitCalls} 次真命中` +
          (cost.cachedHitCalls < cost.cachedReportedCalls
            ? `（${cost.cachedReportedCalls - cost.cachedHitCalls} 次报了 0：那次没吃到缓存）`
            : '')
  if (protocol !== 'anthropic') return base
  // 归因句（§5.8 点名要的那句）：Anthropic 不写显式断点就不计入缓存，本期未启用 cache_control。
  return `${base}该运行走 Anthropic 协议：需显式 cache_control 断点才计入缓存，本期未启用——所以这里的"未报 / 报 0"是客户端没申请，不是网关坏了。`
}
