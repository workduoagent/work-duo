import { describe, expect, it } from 'vitest'
import { readFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

/**
 * 工作台（控制塔）回归——接替 F042/F047 首页断言（2026-10-13 重写）。
 *
 * 演进史：
 *  - F042：dashboard 从 45 行脚手架占位页补成「数字墙 + 功能入口」。
 *  - 2026-10-08：首页菜单移除（内容未定稿），但保持默认落地页。
 *  - 2026-10-13：用户拍板「控制塔」方案（运行态势 + 事件流），dashboard
 *    整页重写为 WorkbenchPage；TopBar 菜单加回「工作台」（key: 'workbench'，
 *    放百宝箱左侧第一位）。
 *
 * 🔴 断言纪律（2026-10-07 铁律）：源码断言必须 ① 用 codeOnly() 剔除注释行
 * （注释里提到旧写法会导致假通过）② 行级正则锚定语句开头 ③ 写完做变异测试。
 */

const HERE = dirname(fileURLToPath(import.meta.url))
const PAGE = readFileSync(join(HERE, 'index.tsx'), 'utf8')
const TOPBAR = readFileSync(join(HERE, '..', '..', 'components', 'layout', 'TopBar.tsx'), 'utf8')
const HOOK = readFileSync(join(HERE, 'hooks', 'useWorkbench.ts'), 'utf8')

/** 剔除注释行后的源码（防「注释里提到旧写法」造成假通过/假失败）。 */
function codeOnly(src: string): string {
  return src
    .split('\n')
    .filter((l) => {
      const t = l.trim()
      return !(t.startsWith('//') || t.startsWith('*') || t.startsWith('/*'))
    })
    .join('\n')
}

describe('工作台控制塔（2026-10-13）', () => {
  it('运行态走 Rust workbench_overview 命令（内存 registry 前端不可遍历）', () => {
    expect(HOOK).toMatch(/invoke<WorkbenchOverview>\('workbench_overview'\)/)
  })

  it('SQLite 可查部分走 workbench-mapper（四个数据源齐备）', () => {
    for (const fn of ['getActiveSquadRuns', 'getTodayStats', 'getRecentSessions', 'getRecentEvents']) {
      expect(HOOK, `hook 缺少数据源 ${fn}`).toContain(fn)
    }
    expect(readFileSync(join(HERE, '..', '..', 'core', 'mapper', 'workbench-mapper.ts'), 'utf8')).toMatch(/export async function/)
  })

  it('门禁与终态事件驱动刷新（不订阅高频 token/thinking 事件）', () => {
    for (const ev of ['agent-awaiting-approval', 'agent-recovery-needed', 'agent-task-done', 'squad-awaiting-approval']) {
      expect(HOOK, `缺少事件订阅 ${ev}`).toContain(`'${ev}'`)
    }
    expect(HOOK).not.toContain("'agent-token-update'")
    expect(HOOK).not.toContain("'agent-event'")
  })

  it('🔴 HITL 决策不落在工作台（铁律：决策收敛在会话页 DecisionCenter）', () => {
    const code = codeOnly(PAGE) + codeOnly(HOOK)
    expect(code).not.toContain('submit_approval_decision')
    expect(code).not.toContain('agent_submit_approval')
    expect(code).not.toContain('agent_submit_plan_decision')
    expect(code).not.toContain('agent_submit_recovery_decision')
  })
})

describe('顶栏「工作台」菜单（接替 2026-10-08 移除的首页）', () => {
  const topCode = codeOnly(TOPBAR)

  it('MENUS 含 workbench 且在百宝箱（treasure）之前', () => {
    const wi = topCode.indexOf("key: 'workbench'")
    const ti = topCode.indexOf("key: 'treasure'")
    expect(wi, '工作台菜单项缺失').toBeGreaterThan(-1)
    expect(wi, '工作台应在百宝箱左侧（MENUS 更靠前）').toBeLessThan(ti)
    expect(topCode).toMatch(/label: '工作台'/)
  })

  it('旧「首页」key 仍不存在（2026-10-08 决策维持）', () => {
    expect(topCode).not.toMatch(/key:\s*'home'/)
    expect(topCode).not.toMatch(/^\s*Home,\s*$/m)
  })

  it("routeToTopKey 对 '/' 精确匹配，不吞掉其他路由的高亮", async () => {
    // 原断言只查「精确匹配分支写在 startsWith 循环之前」的源码文本——那段分支确实存在，
    // 但循环里 `'/'.startsWith` 仍会先命中，bug 全程绿。改为直接跑函数验行为。
    const { routeToTopKey } = await import('../../components/layout/TopBar')
    expect(routeToTopKey('/')).toBe('workbench')
    const cases: [string, string][] = [
      ['/agent-studio', 'agent'],
      ['/squads-workspace', 'squads'],
      ['/knowledge', 'kb'],
      ['/settings', 'settings'],
      ['/model-settings', 'treasure'],
    ]
    for (const [path, key] of cases) {
      expect(routeToTopKey(path), `${path} 不应回落到工作台`).toBe(key)
    }
  })

  it('其余菜单项完整保留', () => {
    for (const label of ['百宝箱', '知识库', '智能体', '小分队', '设置']) {
      expect(topCode, `菜单项 ${label} 不应被误删`).toContain(`label: '${label}'`)
    }
  })
})
