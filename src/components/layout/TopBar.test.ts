import { describe, expect, it } from 'vitest'
import { routeToTopKey } from './TopBar'

/**
 * 顶栏胶囊高亮归属（routeToTopKey）。
 *
 * 回归背景：「工作台」path 是 `/`，前缀匹配循环里 `pathname.startsWith('/')`
 * 对全站路由恒真，导致任何页面进入后高亮都被吞回工作台。
 */
describe('routeToTopKey', () => {
  it.each([
    ['/', 'workbench'],
    ['/agent-studio', 'agent'],
    ['/agent-studio/new', 'agent'],
    ['/agent-studio/a1/chat', 'agent'],
    ['/squads-workspace', 'squads'],
    ['/knowledge', 'kb'],
    ['/knowledge/k1', 'kb'],
    ['/settings', 'settings'],
    ['/sandbox', 'settings'],
    ['/sandbox/python', 'settings'],
    ['/model-settings', 'treasure'],
    ['/mcp-hub', 'treasure'],
    ['/mcp-hub/m1', 'treasure'],
    ['/skill-hub', 'treasure'],
    ['/plugin-hub', 'treasure'],
    ['/server-hub', 'treasure'],
  ] as const)('%s → %s', (pathname, expected) => {
    expect(routeToTopKey(pathname)).toBe(expected)
  })

  it('未注册路由不参与高亮', () => {
    expect(routeToTopKey('/nope')).toBeNull()
  })

  it('子页高亮不得回落到工作台', () => {
    for (const p of ['/agent-studio', '/squads-workspace', '/knowledge', '/settings', '/model-settings']) {
      expect(routeToTopKey(p)).not.toBe('workbench')
    }
  })
})
