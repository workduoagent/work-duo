import { describe, expect, it } from 'vitest'
import { readFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

/**
 * F050 回归：长列表渲染优化（content-visibility）。
 *
 * 背景：长会话（数百轮）此前全量渲染 DOM —— 消息流（MessageList）
 * 无分页/虚拟化，滚动与输入回显随轮次增长明显变慢。
 *
 * 方案选择：**`content-visibility: auto` 而非虚拟化库**。理由：
 *  1. 消息内容高度不一（且含流式打字机），虚拟化需要测量与动态高度维护，
 *     极易出滚动跳变与「行高突变」问题；
 *  2. 项目未装@tanstack/react-virtual，引入新依赖需用户决策；
 *  3. `content-visibility` 是浏览器原生能力，零依赖、零行为风险
 *     （不影响事件绑定、Ctrl+F、可访问性树）。
 *
 * 关键不变量：**必须配`contain-intrinsic-size` 兜底高度** ——
 * 否则视口外元素按 0 高度计算，滚动条长度随滚动跳变（用户能明显感到抖动）。
 */

const HERE = dirname(fileURLToPath(import.meta.url))
const ROOT = join(HERE, '..', '..')
const CHAT = readFileSync(join(ROOT, 'src', 'pages', 'agent-studio', 'chat.scss'), 'utf8')

describe('长列表渲染优化（F050）', () => {
  it('消息流：.agent-chat__msg 启用 content-visibility + 兜底高度', () => {
    // BEM 嵌套写法：&__msg { ... }
    expect(CHAT).toMatch(/&__msg \{[\s\S]*?content-visibility: auto;/)
    expect(CHAT).toMatch(/&__msg \{[\s\S]*?contain-intrinsic-size: auto \d+px;/)
  })
})
