/**
 * 端点解析与探针分发单测（API 直连方案 §5.3 / §5.7，任务单 B14 步 1）。
 *
 * 这批用例存在的理由不是"覆盖率"，而是 B14 立项承诺本身：**用户填根地址也要能通**。
 * 修法前 `resolveProbe` 靠 URL 后缀正则嗅探协议，根地址形态（`https://api.anthropic.com`）
 * 会一路穿过各分支落到默认对话分支——用 OpenAI 报文打 Anthropic 端点，探针必红而引擎能跑。
 * 所以每条反例都写成"修法前会给不同答案"的形状（任务单 B14 验收第 4 条）。
 *
 * 与 Rust 侧的跨语言同形断言在 `src/assets/test/endpoint-vectors.json`（§7.1 单一事实源），
 * 由本文件的向量用例与 `llm/{openai,anthropic}.rs::normalize_endpoint_vectors` 各读同一文件。
 */
import { describe, expect, it } from 'vitest'
import { resolveEndpoint, resolveProbe } from './modelTest'
import endpointVectors from '@/assets/test/endpoint-vectors.json'

/** 解析探针请求体（resolveProbe 的 body 是 JSON 字符串，这里统一成对象便于断言字段集）。 */
function bodyOf(r: { body?: string }): Record<string, unknown> {
  expect(r.body, '对话类探针必须带请求体').toBeTruthy()
  return JSON.parse(r.body ?? '{}') as Record<string, unknown>
}

describe('resolveEndpoint（§4.3A 的 TS 版，与 Rust normalize_endpoint 同形）', () => {
  it('anthropic：根地址 / 带尾斜杠 / /v1 / 完整端点四种形态都补到 /v1/messages', () => {
    expect(resolveEndpoint('https://api.anthropic.com', 'anthropic')).toBe(
      'https://api.anthropic.com/v1/messages',
    )
    expect(resolveEndpoint('https://api.anthropic.com/', 'anthropic')).toBe(
      'https://api.anthropic.com/v1/messages',
    )
    expect(resolveEndpoint('https://api.anthropic.com/v1', 'anthropic')).toBe(
      'https://api.anthropic.com/v1/messages',
    )
    expect(resolveEndpoint('https://api.anthropic.com/v1/messages', 'anthropic')).toBe(
      'https://api.anthropic.com/v1/messages',
    )
  })

  it('anthropic：DeepSeek 兼容层的 /anthropic 与 /anthropic/v1 都不被当成端点已完整', () => {
    expect(resolveEndpoint('https://api.deepseek.com/anthropic', 'anthropic')).toBe(
      'https://api.deepseek.com/anthropic/v1/messages',
    )
    expect(resolveEndpoint('https://api.deepseek.com/anthropic/v1', 'anthropic')).toBe(
      'https://api.deepseek.com/anthropic/v1/messages',
    )
  })

  it('openai：根地址与 /v1 补 /chat/completions，完整端点原样', () => {
    expect(resolveEndpoint('https://gw.example.com', 'openai')).toBe(
      'https://gw.example.com/chat/completions',
    )
    expect(resolveEndpoint('https://gw.example.com/v1/', 'openai')).toBe(
      'https://gw.example.com/v1/chat/completions',
    )
    expect(resolveEndpoint('https://gw.example.com/v1/chat/completions', 'openai')).toBe(
      'https://gw.example.com/v1/chat/completions',
    )
  })

  /**
   * 反例必须给出不同答案：同一输入在两协议下落到不同端点，
   * 否则"协议入参驱动"这句话就是空话（例如两分支写成同一段代码也全绿）。
   */
  it('同一地址在两协议下结果不同（判别性）', () => {
    const base = 'https://api.deepseek.com/anthropic'
    expect(resolveEndpoint(base, 'anthropic')).not.toBe(resolveEndpoint(base, 'openai'))
  })
})

describe('resolveProbe：按 protocol + category 分发（§5.7 订正）', () => {
  /**
   * 判别性反例①：协议 anthropic + **根地址**。
   * 修法前（URL 正则嗅探）：`https://api.anthropic.com` 不匹配 `/v1/messages$`，
   * 穿过各分支落默认对话分支 → 请求体是 OpenAI 形状（messages 里是纯字符串）。
   */
  it('anthropic + 根地址 → URL 补全到 /v1/messages，请求体是 Anthropic 形状', () => {
    const r = resolveProbe('https://api.anthropic.com', 'claude-x', undefined, 'anthropic', 'text')
    expect(r.url).toBe('https://api.anthropic.com/v1/messages')
    expect(r.method).toBe('POST')
    const body = bodyOf(r)
    // Anthropic 形状：content 是块数组，且 max_tokens 必填
    expect(body.messages).toEqual([{ role: 'user', content: [{ type: 'text', text: '模型测试，请回复 OK' }] }])
    expect(body.max_tokens).toBe(10)
    // OpenAI 专属键不得出现
    expect(body.stream).toBeUndefined()
  })

  /**
   * 判别性反例②：协议 openai + 地址长得像 Anthropic。
   * 修法前：`:65` 的 `\/anthropic(\/v1)?$` 正则先命中 → 用 Anthropic 报文打 OpenAI 协议。
   */
  it('openai + 含 /anthropic 的地址 → 走 OpenAI 报文，不被 URL 关键字抢走', () => {
    const r = resolveProbe('https://api.deepseek.com/anthropic', 'ds-x', undefined, 'openai', 'text')
    expect(r.url).toBe('https://api.deepseek.com/anthropic/chat/completions')
    const body = bodyOf(r)
    expect(body.messages).toEqual([{ role: 'user', content: '模型测试，请回复 OK' }])
    expect(body.max_tokens).toBe(10)
  })

  it('stop 序列在两协议下分别落到 stop_sequences / stop', () => {
    const cfg = { stop: 'END, STOP' }
    const a = bodyOf(resolveProbe('https://api.anthropic.com', 'm', cfg, 'anthropic', 'text'))
    const o = bodyOf(resolveProbe('https://gw.example.com', 'm', cfg, 'openai', 'text'))
    expect(a.stop_sequences).toEqual(['END', 'STOP'])
    expect(a.stop).toBeUndefined()
    expect(o.stop).toEqual(['END', 'STOP'])
  })

  /**
   * 非对话分类不沾协议语义（方案 §1.4 / §5.2 规则 1）：向量端点仍按 URL 关键字分派，
   * 且**不做路径拼接**——这条守住"补全只属于对话类"，否则 /embeddings 会被改成 /embeddings/chat/completions。
   */
  it('embedding 分类：即使协议脏值是 anthropic，也不走 Messages 报文、不拼路径', () => {
    const r = resolveProbe('https://gw.example.com/v1/embeddings', 'emb', undefined, 'anthropic', 'embedding')
    expect(r.url).toBe('https://gw.example.com/v1/embeddings')
    expect(bodyOf(r)).toEqual({ model: 'emb', input: 'hi' })
  })

  it('multimodal 属对话类：与 text 同形', () => {
    const r = resolveProbe('https://api.anthropic.com', 'claude-v', undefined, 'anthropic', 'multimodal')
    expect(r.url).toBe('https://api.anthropic.com/v1/messages')
  })
})

/**
 * §7.1 单一事实源接线（B14 步 5）：用例的期望值**来自 JSON 文件本身**，实现来自 resolveEndpoint。
 *
 * 这条接线是双向的——Rust 侧 `openai.rs` / `anthropic.rs` 的 normalize_endpoint_vectors
 * 读同一个文件（步 6 接）。判据自证方式：把 JSON 里任一条 `out` 改错，本文件与 cargo 两侧
 * 必须同时变红；改 `in` 则两侧一起换个输入仍对齐。用例存在但没读文件的那种"假绿"就治在这里。
 */
describe('endpoint-vectors.json → resolveEndpoint（跨语言向量表 TS 侧）', () => {
  it.each(endpointVectors.openai.map((v) => [v.in, v.out] as const))(
    'openai：%s → %s',
    (input, expected) => {
      expect(resolveEndpoint(input, 'openai')).toBe(expected)
    },
  )

  it.each(endpointVectors.anthropic.map((v) => [v.in, v.out] as const))(
    'anthropic：%s → %s',
    (input, expected) => {
      expect(resolveEndpoint(input, 'anthropic')).toBe(expected)
    },
  )

  it('向量表条数与形状达标（§7.1 要求 ≥10 条，含根地址 / /v1 / 完整端点 / 带尾斜杠 / 兼容层）', () => {
    expect(endpointVectors.openai.length).toBeGreaterThanOrEqual(10)
    expect(endpointVectors.anthropic.length).toBeGreaterThanOrEqual(10)
    // 每条都得有 in/out，且 out 必须是绝对地址（防止有人塞一条空期望进来）
    for (const v of [...endpointVectors.openai, ...endpointVectors.anthropic]) {
      expect(v.in).toBeTruthy()
      expect(v.out).toMatch(/^https?:\/\//)
    }
    // 覆盖表点名的三种形态都必须在表里出现过（缺一即"表在、防不住漂移"）
    const anthropicIns = endpointVectors.anthropic.map((v) => v.in)
    expect(anthropicIns.some((u) => u === 'https://api.anthropic.com')).toBe(true)
    expect(anthropicIns.some((u) => u.endsWith('/v1'))).toBe(true)
    expect(anthropicIns.some((u) => u.endsWith('/v1/messages'))).toBe(true)
    expect(anthropicIns.some((u) => u.includes('/anthropic'))).toBe(true)
    expect(anthropicIns.some((u) => u.endsWith('/'))).toBe(true)
  })
})
