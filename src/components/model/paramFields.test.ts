/**
 * 参数置灰判据与"实际生效协议"归一的单测（API 直连方案 §5.2 / §5.4，任务单 B14 步 2）。
 *
 * 这两组判据都必须是纯函数：模型表单与智能体向导共用，一旦在组件里各写一遍 `if` 分支，
 * 就会出现"表单置灰了、向导没置灰"的第二个 M2-5（向导里给角色调的温度等于没调）。
 * 每条用例都写成"判据换一边就给不同答案"的形状，防止置灰逻辑空转。
 */
import { describe, expect, it } from 'vitest'
import { getParamFields, paramDisabledReason } from './paramFields'
import { normalizeApiProtocol, pickProtocolByModelName, type ModelConfig } from '@/core/file/model-file'

function field(key: string, category = 'text') {
  const def = getParamFields(category).find((f) => f.key === key)
  expect(def, `${category} 分类应有 ${key} 字段`).toBeTruthy()
  return def!
}

describe('paramDisabledReason（§5.4 数据驱动置灰）', () => {
  it('频率惩罚 / 存在惩罚在 Anthropic 下置灰并点名，OpenAI 下不置灰', () => {
    for (const key of ['frequencyPenalty', 'presencePenalty']) {
      const def = field(key)
      expect(paramDisabledReason(def, 'anthropic', false), `${key} 应被 Anthropic 拒`).toBe(
        'Anthropic 协议不支持',
      )
      expect(paramDisabledReason(def, 'openai', false), `${key} 在 OpenAI 下不该置灰`).toBeNull()
    }
  })

  it('温度 / Top P / Top K 只在开深度推理时置灰，关着不动', () => {
    for (const key of ['temperature', 'topP', 'topK']) {
      const def = field(key)
      expect(paramDisabledReason(def, 'anthropic', true)).toBe('深度推理开启时不生效')
      expect(paramDisabledReason(def, 'anthropic', false)).toBeNull()
      expect(paramDisabledReason(def, 'openai', true)).toBeNull()
    }
  })

  it('多模态分类的温度 / Top P 同样受 thinking 约束（同类落点不只 text）', () => {
    expect(paramDisabledReason(field('temperature', 'multimodal'), 'anthropic', true)).toBe(
      '深度推理开启时不生效',
    )
    expect(paramDisabledReason(field('topP', 'multimodal'), 'anthropic', true)).toBe(
      '深度推理开启时不生效',
    )
  })

  it('不相关的字段不受影响（上下文大小、最大输出永远可编辑）', () => {
    for (const key of ['contextLength', 'maxTokens', 'stop']) {
      expect(paramDisabledReason(field(key), 'anthropic', true)).toBeNull()
    }
  })

  it('不传协议时一律不置灰——非对话分类没有协议语义', () => {
    expect(paramDisabledReason(field('frequencyPenalty'), undefined, true)).toBeNull()
    expect(paramDisabledReason(field('dimensions', 'embedding'), undefined, undefined)).toBeNull()
  })

  it('reasoning 开关在 Anthropic 下换标签与提示（§5.4 末段）', () => {
    const def = field('reasoning')
    expect(def.labelFor?.anthropic).toBe('深度推理（thinking）')
    expect(def.hintFor?.anthropic).toContain('带工具的任务轮不启用')
    expect(def.labelFor?.openai, 'openai 侧不该有特化标签，走原 label').toBeUndefined()
  })
})

describe('normalizeApiProtocol（§5.2 规则 1/3，保存口的脏值归一）', () => {
  it('对话类保留用户选的协议', () => {
    expect(normalizeApiProtocol({ category: 'text', provider: 'custom', apiProtocol: 'anthropic' })).toBe(
      'anthropic',
    )
    expect(
      normalizeApiProtocol({ category: 'multimodal', provider: 'openai', apiProtocol: 'anthropic' }),
    ).toBe('anthropic')
  })

  /** 判别性反例③：分类切到 embedding → 协议不留 anthropic 脏值。 */
  it('非对话分类一律落 openai，不管屏面上选过什么', () => {
    for (const category of ['embedding', 'rerank', 'image', 'stt', 'tts']) {
      expect(
        normalizeApiProtocol({ category, provider: 'custom', apiProtocol: 'anthropic' }),
        `${category} 不该带 anthropic 落库`,
      ).toBe('openai')
    }
  })

  it('讯飞分支走签名 WebSocket，协议列同样归 openai', () => {
    expect(
      normalizeApiProtocol({ category: 'text', provider: 'iflytek', apiProtocol: 'anthropic' }),
    ).toBe('openai')
  })

  it('缺省协议显式化为 openai（旧库无该字段时的读法）', () => {
    expect(normalizeApiProtocol({ category: 'text', provider: 'deepseek' })).toBe('openai')
  })
})

/** §5.8 归因句的数据来源：runs 页只有 agent_run.llm_model 这个名字，得回查模型表。 */
describe('pickProtocolByModelName（runs 页的协议回查）', () => {
  const models: Array<Pick<ModelConfig, 'modelName' | 'category' | 'provider' | 'apiProtocol'>> = [
    { modelName: 'claude-x', category: 'text', provider: 'custom', apiProtocol: 'anthropic' as const },
    { modelName: 'gpt-x', category: 'text', provider: 'openai', apiProtocol: 'openai' as const },
    { modelName: '同名不同协议 A', category: 'text', provider: 'custom', apiProtocol: 'anthropic' as const },
    { modelName: '同名不同协议 B', category: 'embedding', provider: 'custom', apiProtocol: 'anthropic' as const },
  ]

  it('唯一命中才给协议', () => {
    expect(pickProtocolByModelName(models, 'claude-x')).toBe('anthropic')
    expect(pickProtocolByModelName(models, 'gpt-x')).toBe('openai')
  })

  it('同名多条协议不一致 / 查无此模型 / 名字为空 → undefined（宁可不写归因句）', () => {
    expect(pickProtocolByModelName(models, '没有这个模型')).toBeUndefined()
    expect(pickProtocolByModelName(models, '')).toBeUndefined()
    expect(pickProtocolByModelName(models, null)).toBeUndefined()
    // 一条 text + anthropic、一条 embedding（协议列无语义 → 归一后是 openai）：对不上，不给结论
    expect(
      pickProtocolByModelName(
        [
          { ...models[0], modelName: 'dup' },
          { ...models[0], modelName: 'dup', apiProtocol: 'openai' },
        ],
        'dup',
      ),
    ).toBeUndefined()
  })

  it('非对话分类的同名行不掺混：embedding 那条永远算 openai', () => {
    expect(pickProtocolByModelName([models[3]], '同名不同协议 B')).toBe('openai')
  })
})
