import { describe, expect, it } from 'vitest'
import { readFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import {
  ENDED_REASON_LABELS,
  PIN_KIND_LABELS,
  STATUS_META,
  STATUS_ORDER,
  endedReasonLabel,
} from './runs-meta'
import { routeToTopKey } from '@/components/layout/TopBar'
import { agentRunsPath } from '@/core/router/paths'
import type { AgentRunStatus } from '@/types/database'

/**
 * M0 运行记录的展示口径断言。
 *
 * 这里守的是"枚举对齐"：状态集与后端 `src-tauri/src/agent/run.rs::status` 手工同源，
 * 一旦后端加状态而前端漏配标签，页面会渲染出 `undefined` 标签——肉眼扫不出来，只能断言挡。
 */
describe('运行记录状态口径', () => {
  const ALL: AgentRunStatus[] = [
    'running',
    'awaiting_decision',
    'succeeded',
    'partial',
    'failed',
    'cancelled',
    'blocked',
  ]

  it('每个状态都有中文标签与语义色，且筛选顺序与标签表键集一致', () => {
    for (const s of ALL) {
      expect(STATUS_META[s], `状态 ${s} 缺展示口径`).toBeDefined()
      expect(STATUS_META[s].label).toBeTruthy()
      expect(STATUS_META[s].variant).toBeTruthy()
    }
    expect([...STATUS_ORDER].sort()).toEqual([...ALL].sort())
    expect(Object.keys(STATUS_META).sort()).toEqual([...ALL].sort())
  })

  it('终态原因有标签，未知原因原样暴露而不是兜成"未知"', () => {
    expect(ENDED_REASON_LABELS.orphaned).toContain('进程中断')
    expect(ENDED_REASON_LABELS.health_failed).toContain('活体检查')
    expect(endedReasonLabel('user_cancel')).toBe('用户取消')
    expect(endedReasonLabel('brand_new_reason')).toBe('brand_new_reason')
    expect(endedReasonLabel(undefined)).toBe('—')
  })

  /**
   * 原因码清单同样**从 Rust 源里抠**（`run.rs::reason`），不手抄——
   * 手抄的那份永远绿：后端加一档（如 T2 的 health_failed），这里不会自己变长，
   * 要等到用户在页面上看到一个裸码才被发现。
   */
  it('Rust 侧每个终态原因都有中文标签（清单取自源码，不靠手抄）', () => {
    const here = dirname(fileURLToPath(import.meta.url))
    const src = readFileSync(join(here, '../../../src-tauri/src/agent/run.rs'), 'utf8')
    const block = /pub mod reason \{([\s\S]*?)\n\}/.exec(src)?.[1] ?? ''
    const codes = [...block.matchAll(/pub const \w+: &str = "([^"]+)"/g)].map((m) => m[1])
    expect(codes.length, '没能从 run.rs 里解析出 reason 常量').toBeGreaterThan(5)
    expect(codes).toContain('health_failed')
    for (const code of codes) {
      expect(ENDED_REASON_LABELS[code], `原因码 ${code} 缺中文标签`).toBeTruthy()
    }
  })

  /**
   * 资产快照的每种 kind 都要有中文标题。
   * kind 清单**从 Rust 源里抠**（`run.rs::pin_kind`），不再手抄一份——
   * 手抄的那份永远绿：后端加了 kind，测试里的数组不会自己变长，漏配要到页面上才看见。
   */
  it('资产快照的每种 kind 都有标题（清单取自 Rust 源，不靠手抄）', () => {
    const here = dirname(fileURLToPath(import.meta.url))
    const src = readFileSync(join(here, '../../../src-tauri/src/agent/run.rs'), 'utf8')
    const block = /pub mod pin_kind \{([\s\S]*?)\n\}/.exec(src)?.[1] ?? ''
    const kinds = [...block.matchAll(/pub const \w+: &str = "([^"]+)"/g)].map((m) => m[1])
    // 抠不到东西就是解析崩了（改了格式），必须让这一条变红而不是"零个 kind 全通过"
    expect(kinds.length, '没能从 run.rs 里解析出 pin_kind 常量').toBeGreaterThan(5)
    expect(kinds).toContain('rule')
    for (const kind of kinds) {
      expect(PIN_KIND_LABELS[kind], `kind ${kind} 缺标题`).toBeTruthy()
    }
  })
})

describe('运行记录的路由归属', () => {
  it('顶栏高亮落在「智能体」而不是别项', () => {
    expect(routeToTopKey(agentRunsPath)).toBe('agent')
  })
})
