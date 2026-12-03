// @vitest-environment node
/**
 * T5-b「运行中追加引导」的前端机检。
 *
 * 手法沿用本仓既有先例（`runs.test.ts` / `ddl-contract.test.ts`）：这条链要真 App + 真运行
 * 才能跑行为测试，单元层做不到；而回归恰恰发生在"有人把某一行删了/改了名"的时刻——
 * 那就按源码形状钉。三处同源（Rust 词表、库表列名、界面标签）任何一处漂移都当场红。
 */
import { describe, expect, it } from 'vitest'
import { readFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { GUIDANCE_COMPOSER_HINT, GUIDANCE_STATUS_LABELS, guidanceStatusLabel } from './guidance-meta'

const HERE = dirname(fileURLToPath(import.meta.url))
const SRC = (rel: string) => readFileSync(join(HERE, rel), 'utf8')
/**
 * 剥掉注释行再断言。机检查的是"实现还在不在"，不是"文档里提没提"——
 * 不剥的话，一句解释旧行为的注释就能让 `not.toContain` 变红（本文件第一版就撞上了），
 * 反过来它也能让"只剩注释"的失效实现看起来仍然绿。口径同 `mcp-contract-check.mjs`。
 */
const CODE = (src: string) =>
  src
    .split('\n')
    .filter((l) => !/^\s*(\/\/|\/\*|\*|\{\/\*)/.test(l))
    .join('\n')
const RAW = {
  guidance: SRC('../../../../src-tauri/src/agent/engine/guidance.rs'),
}
const RUST = {
  guidance: CODE(RAW.guidance),
  events: CODE(SRC('../../../../src-tauri/src/agent/events.rs')),
  commands: CODE(SRC('../../../../src-tauri/src/agent/commands.rs')),
  lib: CODE(SRC('../../../../src-tauri/src/lib.rs')),
  mcp: CODE(SRC('../../../../src-tauri/src/mcp_server.rs')),
  runtime: CODE(SRC('../../../../src-tauri/src/agent/engine/runtime.rs')),
  toolRound: CODE(SRC('../../../../src-tauri/src/agent/engine/tool_round.rs')),
}
const FE = {
  useChatRun: CODE(SRC('./useChatRun.ts')),
  composer: CODE(SRC('./ChatComposer.tsx')),
  list: CODE(SRC('./MessageList.tsx')),
  types: CODE(SRC('./types.ts')),
}

/** 从 Rust 源码里抠 `pub mod inject_status { pub const X: &str = "v"; ... }` 的取值集。 */
function rustInjectStatuses(): string[] {
  const block = /pub mod inject_status \{([\s\S]*?)\n\}/.exec(RUST.guidance)?.[1] ?? ''
  return [...block.matchAll(/pub const \w+: &str = "([^"]+)"/g)].map((m) => m[1])
}

describe('插话状态词表（三处同源）', () => {
  it('界面标签的键集等于 Rust inject_status 的取值集（清单取自源码，不靠手抄）', () => {
    const codes = rustInjectStatuses()
    expect(codes.length, '没能从 guidance.rs 里解析出 inject_status 常量').toBe(3)
    expect(Object.keys(GUIDANCE_STATUS_LABELS).sort()).toEqual([...codes].sort())
  })

  it('三档标签各不相同，且各自说清自己那一档', () => {
    expect(GUIDANCE_STATUS_LABELS.queued).toContain('下一个工具轮边界')
    expect(GUIDANCE_STATUS_LABELS.delivered).toContain('已生效')
    expect(GUIDANCE_STATUS_LABELS.dropped).toContain('未生效')
    const labels = Object.values(GUIDANCE_STATUS_LABELS)
    expect(new Set(labels).size, '三档共用一句标签 = 界面上读不出差别').toBe(labels.length)
  })

  it('未登记的状态原样暴露，不兜成「未知」', () => {
    expect(guidanceStatusLabel('some_new_status')).toBe('some_new_status')
  })

  it('排队语义的说法不带"立刻/立即生效"（不许让人以为插话会打断当前这一步）', () => {
    for (const [k, v] of Object.entries(GUIDANCE_STATUS_LABELS)) {
      // 「不打断」是允许的说法，「立刻打断 / 立即生效」不是
      expect(v, `${k} 的标签把排队说成了立即生效`).not.toMatch(/立刻|立即生效/)
    }
    expect(GUIDANCE_COMPOSER_HINT).toContain('不打断当前这一步')
  })
})

describe('前端接线（命令、事件、入口）', () => {
  it('运行中发送走 submit_run_guidance，不再吞掉这次输入（P9 的原行为）', () => {
    expect(FE.useChatRun).toContain("'submit_run_guidance'")
    expect(FE.useChatRun).not.toContain('if (!text || isRunning || !agent) return')
    expect(FE.useChatRun).toMatch(/if \(isRunning\) \{\s*void sendGuidance\(text\)/)
  })

  it('插话气泡插在"进行中的回答"之前，不追加到末尾', () => {
    // 追加到末尾会让 live agent 气泡不再是最后一条：流式回填与终态固化双双失效
    expect(FE.useChatRun).toContain('const liveAgentTail = !!last && last.role === \'agent\'')
    expect(FE.useChatRun).toContain('const at = liveAgentTail ? prev.length - 1 : prev.length')
  })

  it('重新生成会跳过插话气泡去找本轮真正的提问', () => {
    expect(FE.useChatRun).toContain('while (from > 0 && messages[from]?.guidance) from -= 1')
  })

  it('订阅 agent-run-guidance，且事件名与 Rust 常量一致', () => {
    expect(RUST.events).toContain('pub const EVT_RUN_GUIDANCE: &str = "agent-run-guidance"')
    expect(FE.useChatRun).toContain("'agent-run-guidance'")
    // 气泡上有渲染，否则订到事件也没地方显示
    expect(FE.list).toContain('guidanceStatusLabel(m.guidance.status)')
    expect(FE.types).toContain('guidance?: { id: string; status: GuidanceStatus }')
  })

  it('运行中的输入条给「停止」与「追加引导」两个按钮，且写清排队语义', () => {
    expect(FE.composer).toContain('GUIDANCE_COMPOSER_HINT')
    expect(FE.composer).toContain('追加引导：这句话排队到下一个工具轮边界生效')
    // 停止按钮不能被替换掉（旧实现运行中只有停止）——两个都得在
    expect(FE.composer).toMatch(/title="停止"[\s\S]*title="追加引导/)
  })
})

describe('后端接线（两个入口共用一条实现，且不复用 resolve_subtask）', () => {
  it('Tauri 命令与 MCP 工具都落到 enqueue_run_guidance 这一条实现', () => {
    expect(RUST.lib).toContain('agent::commands::submit_run_guidance')
    expect(RUST.mcp).toContain('"agent_submit_guidance"')
    expect(RUST.commands).toContain('pub async fn enqueue_run_guidance(')
    expect(RUST.commands).toContain('crate::agent::engine::guidance::inject_source::UI')
    expect(RUST.mcp).toContain('crate::agent::engine::guidance::inject_source::MCP')
    // 只有一个实现体：MCP 不许再抄一份入队逻辑
    expect(RUST.mcp).toContain('commands::enqueue_run_guidance(')
  })

  it('插话入口不看 is_blocked()（P10：那条早退会把"现在插一句"挡死）', () => {
    const start = RUST.commands.indexOf('pub async fn enqueue_run_guidance(')
    expect(start, '找不到 enqueue_run_guidance').toBeGreaterThan(-1)
    const body = RUST.commands.slice(start, start + 2600)
    expect(body).not.toContain('is_blocked()')
    expect(body).toContain('resolve_task_state(agent_id)')
  })

  it('单 Agent 运行链路不再硬传 None（安全点钩子已接上）', () => {
    expect(RUST.runtime).toContain('guidance_hook.as_ref(),')
    expect(RUST.runtime).not.toContain(
      '// S2（§4.11）：单 Agent 路径无小分队插话信箱，None=安全点钩子不生效。',
    )
    // 收尾兜底必须在守卫里，不在七条出口各写一遍
    expect(RUST.runtime).toContain('struct GuidanceFlushGuard')
    expect(RUST.runtime).toContain('let _guidance_flush = GuidanceFlushGuard {')
  })

  it('接管指示复用同一份文案，不再另拼一条', () => {
    expect(RUST.toolRound).toContain('crate::agent::engine::guidance::format_guidance_user_msg')
    expect(RUST.toolRound).not.toContain('（用户接管并补充指示：')
  })
})
