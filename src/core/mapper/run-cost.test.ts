import { describe, expect, it } from 'vitest'
import { aggregateRunCost, cacheVerdictText, type RunCost, type TraceEvent } from './run-cost'

/**
 * T3-c 成本归因的口径测试。
 *
 * 这些数字不是编的：`2906 / 4847 / 4903 / 12656` 取自 dev 库真实一条轨迹
 * （`run-1796265932769-0`，1 步任务）。用它做用例，是因为那条轨迹正好演示了
 * 这轮最要紧的事实——**规划调用不发 `agent-llm-usage`**，
 * 只把它当噪声就会得出"各步之和 ≈ 记账"这种含糊口径。
 */
const mk = (event: string, ts: number, payload: Record<string, unknown> = {}): TraceEvent =>
  ({ event, ts_ms: ts, payload } as TraceEvent)

const stepEv = (ts: number, type: string, step: number, extra: Record<string, unknown> = {}) =>
  mk('agent-event', ts, { type, plan: { step, total: 2, title: `步骤 ${step}`, ...extra } })

describe('运行成本归因（T3-c）', () => {
  const totals = { promptTokens: 12656, completionTokens: 324 }

  it('规划调用不发 usage 事件时，四条独立判据都成立', () => {
    const events = [
      // 真实轨迹里 agent-token-update 有两条（规划 2906、react 收尾 9750）。
      // 它**不能**当校验源：分段累计、取消时还会补发 0——所以只留在这里当历史样本。
      mk('agent-token-update', 1000, { promptTokens: 2906, completionTokens: 169 }),
      stepEv(1001, 'step_started', 1),
      mk('agent-llm-usage', 2000, { promptTokens: 4847, completionTokens: 47 }),
      mk('agent-llm-usage', 3000, { promptTokens: 4903, completionTokens: 108 }),
      stepEv(3100, 'step_finished', 1),
      mk('agent-token-update', 3150, { promptTokens: 9750, completionTokens: 155 }),
      mk('agent-task-done', 3200, { promptTokens: 12656, completionTokens: 324 }),
    ]
    const c = aggregateRunCost(events, totals)
    expect(c.recordedCalls).toBe(2)
    expect(c.steps).toHaveLength(1)
    expect(c.steps[0].promptTokens).toBe(9750)
    // 第三桶由减法得出，吃掉"不发 usage 事件的调用"——这就是 2906 那笔规划
    expect(c.unrecordedPromptTokens).toBe(2906)
    expect(c.outside.promptTokens).toBe(0)
    expect(c.checks).toEqual({
      usageWithinLedger: true,
      ledgerMatchesTaskDone: true,
      wallWithinRun: true,
    })
    expect(c.reconciles).toBe(true)
  })

  it('各步之和小于记账时不硬凑相等，差额单独成桶', () => {
    // 只算 agent-llm-usage 会得 9750，与记账差 2906；把它塞进步骤里就是造假
    const events = [
      stepEv(1000, 'step_started', 1),
      mk('agent-llm-usage', 2000, { promptTokens: 9750, completionTokens: 155 }),
      stepEv(3000, 'step_finished', 1),
    ]
    const c = aggregateRunCost(events, totals)
    expect(c.steps[0].promptTokens).toBe(9750)
    expect(c.unrecordedPromptTokens).toBe(2906)
    expect(c.steps[0].promptTokens + c.unrecordedPromptTokens).toBe(totals.promptTokens)
  })

  it('重试的同一步墙钟累加而不是覆盖', () => {
    const events = [
      stepEv(0, 'step_started', 1),
      stepEv(1000, 'step_finished', 1),
      stepEv(2000, 'step_started', 1),
      stepEv(3000, 'step_finished', 1),
    ]
    const c = aggregateRunCost(events, { promptTokens: 0, completionTokens: 0 })
    expect(c.steps[0].wallMs, '两段 1000ms 应相加，不是取最后一段').toBe(2000)
  })

  it('步骤被阻断没等到 finished 时，下一段的开始时刻替它收尾', () => {
    const events = [stepEv(0, 'step_started', 1), stepEv(1500, 'step_started', 2)]
    const c = aggregateRunCost(events, { promptTokens: 0, completionTokens: 0 })
    expect(c.steps.find((x) => x.step === 1)?.wallMs, '不隐式丢掉第一段墙钟').toBe(1500)
  })

  it('进程被杀导致最后一步没有结束事件时，wallMs 留空而不是编一个', () => {
    const events = [stepEv(0, 'step_started', 1), mk('agent-llm-usage', 500, { promptTokens: 10 })]
    const c = aggregateRunCost(events, { promptTokens: 10, completionTokens: 0 })
    expect(c.steps[0].wallMs).toBeUndefined()
    expect(c.reconciles).toBe(true)
  })

  it('落在任何步骤区间之外的调用单独成桶，不从总账上掉下去', () => {
    const events = [
      mk('agent-llm-usage', 100, { promptTokens: 700, completionTokens: 20 }),
      stepEv(200, 'step_started', 1),
      mk('agent-llm-usage', 300, { promptTokens: 300, completionTokens: 5 }),
      stepEv(400, 'step_finished', 1),
    ]
    const c = aggregateRunCost(events, { promptTokens: 1000, completionTokens: 25 })
    expect(c.outside.promptTokens).toBe(700)
    expect(c.steps[0].promptTokens).toBe(300)
    expect(c.unrecordedPromptTokens).toBe(0)
    expect(c.reconciles).toBe(true)
  })

  it('工具耗时按事件自带的步骤归属；没执行的算 toolUnexecuted 而不是 0 毫秒', () => {
    const events = [
      stepEv(0, 'step_started', 1),
      mk('agent-event', 100, {
        type: 'tool_finished',
        step: { step: 1, durationMs: 900, status: 'success' },
      }),
      // 审批跳过的那条没有 durationMs：工具根本没跑，算 0 毫秒会伪装成"跑了但很快"
      mk('agent-event', 200, { type: 'tool_finished', step: { step: 1, status: 'failed' } }),
      stepEv(300, 'step_finished', 1),
    ]
    const c = aggregateRunCost(events, { promptTokens: 0, completionTokens: 0 })
    expect(c.steps[0].toolMs).toBe(900)
    expect(c.steps[0].toolCalls).toBe(2)
    expect(c.steps[0].toolUnexecuted).toBe(1)
  })

  it('没有步骤序号的工具调用归到步骤外（自由会话没有计划事件）', () => {
    const events = [mk('agent-event', 100, { type: 'tool_finished', step: { durationMs: 5 } })]
    const c = aggregateRunCost(events, { promptTokens: 0, completionTokens: 0 })
    expect(c.steps).toHaveLength(0)
    expect(c.outside.toolCalls).toBe(1)
    expect(c.outside.toolMs).toBe(5)
  })

  it('事件乱序进来也按时间走（归属与墙钟不受数组顺序影响）', () => {
    const ordered = [
      stepEv(1000, 'step_started', 1),
      mk('agent-llm-usage', 1500, { promptTokens: 400, completionTokens: 10 }),
      stepEv(2000, 'step_finished', 1),
    ]
    const shuffled = [ordered[2], ordered[0], ordered[1]]
    const a: RunCost = aggregateRunCost(ordered, { promptTokens: 400, completionTokens: 10 })
    const b: RunCost = aggregateRunCost(shuffled, { promptTokens: 400, completionTokens: 10 })
    expect(b).toEqual(a)
  })

  /**
   * 反例必须能给出不同答案：usage 总和超过记账（重复计数 / 台账没更新）时
   * `reconciles` 要变 false，而不是被某个桶悄悄吸掉。
   */
  it('usage 总和超过记账时报不平，而不是抹平它', () => {
    const events = [
      stepEv(0, 'step_started', 1),
      mk('agent-llm-usage', 100, { promptTokens: 5000, completionTokens: 10 }),
      stepEv(200, 'step_finished', 1),
    ]
    const c = aggregateRunCost(events, { promptTokens: 3000, completionTokens: 10 })
    expect(c.unrecordedPromptTokens).toBe(-2000)
    expect(c.reconciles).toBe(false)
  })

  it('没有任何 usage 事件的纯规划运行：全部落在第三桶', () => {
    const events = [stepEv(0, 'step_started', 1), stepEv(100, 'step_finished', 1)]
    const c = aggregateRunCost(events, { promptTokens: 2906, completionTokens: 169 })
    expect(c.recordedCalls).toBe(0)
    expect(c.unrecordedPromptTokens).toBe(2906)
    expect(c.reconciles).toBe(true)
  })
  /**
   * T4-a 的缓存判定。`undefined`（网关不透传）与 `0`（透传了但没命中）
   * 必须给出不同答案——把它们塌成一个数，"前缀有没有被复用"这个问题就永远答不了。
   */
  it('缓存命中：网关没报与报了 0 是两件事', () => {
    const withCache = [
      stepEv(0, 'step_started', 1),
      mk('agent-llm-usage', 10, { promptTokens: 500, completionTokens: 5, cachedTokens: 400 }),
      mk('agent-llm-usage', 20, { promptTokens: 500, completionTokens: 5, cachedTokens: 0 }),
      stepEv(30, 'step_finished', 1),
    ]
    const a = aggregateRunCost(withCache, { promptTokens: 1000, completionTokens: 10 })
    expect(a.cachedPromptTotal).toBe(400)
    expect(a.cachedReportedCalls, '报了 0 也算"报过"，否则覆盖率会虚高').toBe(2)
    // "报过"与"真命中"是两个数：界面上说成"覆盖 2/2 次"会被读成两次都命中了
    expect(a.cachedHitCalls).toBe(1)
    expect(a.steps[0].cachedPromptTokens).toBe(400)

    // 同一个 usage 事件但完全没有 cachedTokens 字段 ⇒ 整轮判"网关未报"
    const noField = [
      stepEv(0, 'step_started', 1),
      mk('agent-llm-usage', 10, { promptTokens: 500, completionTokens: 5 }),
      stepEv(30, 'step_finished', 1),
    ]
    const b = aggregateRunCost(noField, { promptTokens: 500, completionTokens: 5 })
    expect(b.cachedPromptTotal, '一次都没报时必须是 undefined，不能是 0').toBeUndefined()
    expect(b.cachedReportedCalls).toBe(0)
    expect(b.steps[0].cachedPromptTokens).toBeUndefined()
    // 全 0 命中：机制存在但没吃到 ⇒ cachedPromptTotal 是 0 而不是 undefined
    const allZero = [
      stepEv(0, 'step_started', 1),
      mk('agent-llm-usage', 10, { promptTokens: 500, completionTokens: 5, cachedTokens: 0 }),
      stepEv(30, 'step_finished', 1),
    ]
    const c = aggregateRunCost(allZero, { promptTokens: 500, completionTokens: 5 })
    expect(c.cachedPromptTotal).toBe(0)
    expect(c.cachedReportedCalls).toBe(1)
  })

  // B02·F-T6-01：机器状态命令清单——装包/系统命令要出现在运行档案的账上。
  describe('机器状态留痕（B02）', () => {
    it('machine_state_command 事件聚合去重，空数组=没改过', () => {
      const events = [
        stepEv(0, 'step_started', 1),
        mk('agent-event', 10, { type: 'machine_state_command', message: 'pip install pytest' }),
        mk('agent-event', 20, { type: 'machine_state_command', message: 'pip install pytest' }), // 同一条重跑：去重
        mk('agent-event', 30, { type: 'machine_state_command', message: 'reg add HKCU\\Foo /v x' }),
        mk('agent-llm-usage', 40, { promptTokens: 500, completionTokens: 5 }),
        stepEv(50, 'step_finished', 1),
      ]
      const c = aggregateRunCost(events, { promptTokens: 500, completionTokens: 5 })
      expect(c.machineStateCommands).toEqual(['pip install pytest', 'reg add HKCU\\Foo /v x'])
      // 判别力：没有事件时是空数组，不是 undefined——"没改过"与"读不出"要分开
      const none = aggregateRunCost(
        [stepEv(0, 'step_started', 1), stepEv(50, 'step_finished', 1)],
        { promptTokens: 0, completionTokens: 0 },
      )
      expect(none.machineStateCommands).toEqual([])
    })
  })

})

/**
 * §5.8 缓存格判据（B14 步 4）。
 *
 * 三条输入必须给出三句不同的话——原方案只写了两个状态，因为当时假设
 * "Anthropic 分支没有 cache_control → 天然落『网关未报』"。网关实测回了
 * `cache_read_input_tokens: 0`（按 Option 纪律是 Some(0)，不是 None），
 * 那个假设当场不成立：不补"报 0"这一态，UI 会把"我们没申请缓存"说成"网关没透传"。
 */
describe('缓存格三态判据 cacheVerdictText（§5.8 订正）', () => {
  const shape = { recordedCalls: 5, totalPromptTokens: 1000 }

  const none = cacheVerdictText({ ...shape, cachedPromptTotal: undefined, cachedReportedCalls: 0, cachedHitCalls: 0 })
  const zero = cacheVerdictText({ ...shape, cachedPromptTotal: 0, cachedReportedCalls: 5, cachedHitCalls: 0 })
  const hit = cacheVerdictText({ ...shape, cachedPromptTotal: 400, cachedReportedCalls: 5, cachedHitCalls: 3 })

  it('三态两两不同（反例必须能给出不同答案）', () => {
    expect(none).not.toBe(zero)
    expect(none).not.toBe(hit)
    expect(zero).not.toBe(hit)
  })

  it('没报字段 → 说"无法证明"，且不出现任何"命中 0"的说法', () => {
    expect(none).toContain('网关未在响应里报缓存命中')
    expect(none).toContain('无法证明')
    expect(none).not.toContain('命中 0 token')
    expect(none).not.toContain('%')
  })

  it('报了但全 0 → 说"机制存在、没吃到、可修"，且不说"未报"', () => {
    expect(zero).toContain('整轮命中 0 token')
    expect(zero).toContain('属可修一侧')
    expect(zero).not.toContain('网关未在响应里报缓存命中')
  })

  it('有命中 → 给百分比与真命中次数，并把"报了但没吃到"的差额单独点出', () => {
    expect(hit).toContain('缓存命中 400 token')
    expect(hit).toContain('40%')
    expect(hit).toContain('其中 3 次真命中')
    expect(hit).toContain('2 次报了 0')
  })

  it('"报了几次"用报出字段的调用数，不是 usage 事件总数（旧文案把两者混为一谈）', () => {
    const partial = cacheVerdictText({
      ...shape,
      cachedPromptTotal: 400,
      cachedReportedCalls: 2,
      cachedHitCalls: 2,
    })
    expect(partial).toContain('2 次调用报了这个字段')
    expect(partial).not.toContain('5 次调用报了这个字段')
  })

  it('Anthropic 归因句只加在 anthropic 运行上，且加完三态仍可分辨', () => {
    const noneA = cacheVerdictText({ ...shape, cachedPromptTotal: undefined, cachedReportedCalls: 0, cachedHitCalls: 0 }, 'anthropic')
    const zeroA = cacheVerdictText({ ...shape, cachedPromptTotal: 0, cachedReportedCalls: 5, cachedHitCalls: 0 }, 'anthropic')
    expect(noneA).toContain('Anthropic 协议')
    expect(zeroA).toContain('cache_control')
    expect(none).not.toContain('Anthropic')
    expect(zero).not.toContain('Anthropic')
    expect(noneA).not.toBe(zeroA)
  })

  it('协议未知（旧数据 / 模型已删）时不写归因句，只陈述本轮事实', () => {
    expect(cacheVerdictText({ ...shape, cachedPromptTotal: 0, cachedReportedCalls: 5, cachedHitCalls: 0 }, undefined)).toBe(zero)
  })
})
