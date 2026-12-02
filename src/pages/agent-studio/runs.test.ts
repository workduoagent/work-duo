import { describe, expect, it } from 'vitest'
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
    expect(endedReasonLabel('user_cancel')).toBe('用户取消')
    expect(endedReasonLabel('brand_new_reason')).toBe('brand_new_reason')
    expect(endedReasonLabel(undefined)).toBe('—')
  })

  it('资产快照的每种 kind 都有标题', () => {
    for (const kind of ['role', 'skill', 'mcp_server', 'mcp_tool', 'plugin', 'knowledge', 'server']) {
      expect(PIN_KIND_LABELS[kind], `kind ${kind} 缺标题`).toBeTruthy()
    }
  })
})

describe('运行记录的路由归属', () => {
  it('顶栏高亮落在「智能体」而不是别项', () => {
    expect(routeToTopKey(agentRunsPath)).toBe('agent')
  })
})
