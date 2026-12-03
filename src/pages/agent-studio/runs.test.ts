import { describe, expect, it } from 'vitest'
import { readFileSync, readdirSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import {
  CHANGE_OP_LABELS,
  COST_CHECK_LABELS,
  ENDED_REASON_LABELS,
  PIN_KIND_LABELS,
  RESUME_BLOCK_LABELS,
  RESUMABLE_STATUSES,
  STATUS_META,
  STATUS_ORDER,
  endedReasonLabel,
  hunkLabel,
  resumeBlockLabel,
  snapshotBytes,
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
   * T5-a 的判别性判据在读侧的镜像：**两种中断必须读得出差别**。
   * 后端把终态拆成两个值，若前端给它们配同一句标签，用户看到的仍是一个"中断"，
   * 这条判据等于白做——所以这里断言标签文本不相等，而不只是"都有标签"。
   */
  it('等决策时被杀与干活中被杀是两个不同的原因码与两句不同的话', () => {
    expect(ENDED_REASON_LABELS.orphaned).toBeTruthy()
    expect(ENDED_REASON_LABELS.orphaned_awaiting).toBeTruthy()
    expect(ENDED_REASON_LABELS.orphaned).not.toBe(ENDED_REASON_LABELS.orphaned_awaiting)
    expect(ENDED_REASON_LABELS.orphaned_awaiting).toContain('等你决策')
    // 挂起态本身仍是「等待决策」，且必须在筛选顺序里（否则运行列表筛不到它）。
    expect(STATUS_META.awaiting_decision.label).toBe('等待决策')
    expect(STATUS_ORDER).toContain('awaiting_decision')
  })

  /**
   * T5-a 的界面这半边：挂起/复原要有事件，且运行记录页必须订它。
   * 后端把台账翻了但页面不重查，用户看到的仍是"进行中"——那这条判据只过了库那一半。
   * 断言取自源码（与 `every_decision_card_broadcast_parks_the_ledger` 同一手法）：
   * 有人把事件名改掉或把订阅删了，这里当场红。
   */
  it('运行记录页订阅了挂起状态事件（agent-run-status）', () => {
    const here = dirname(fileURLToPath(import.meta.url))
    const page = readFileSync(join(here, 'runs.tsx'), 'utf8')
    const rust = readFileSync(join(here, '../../../src-tauri/src/agent/events.rs'), 'utf8')
    expect(rust).toContain('pub const EVT_RUN_STATUS: &str = "agent-run-status"')
    expect(page).toContain("'agent-run-status'")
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

/**
 * T3-b 文件改动区的两条口径。
 *
 * op 标签清单**从 Rust 源里抠**（扫所有声明 `file_mutating: true` 的 ToolBehavior），
 * 不手抄五个名字：手抄的那份永远绿，等新加一个文件变更工具带着新 op 上来，
 * 页面才显示出一个裸码——而那正是用户判断「这块能不能撤」要读的那两个字。
 */
describe('逐块改动台账的展示口径', () => {
  const hereDir = dirname(fileURLToPath(import.meta.url))
  it('每个文件变更类工具的 op 都有中文标签（清单取自 Rust 源，不靠手抄）', () => {
    const here = dirname(fileURLToPath(import.meta.url))
    const engineDir = join(here, '../../../src-tauri/src/agent/engine')
    const ops = new Set<string>()
    for (const rel of readdirSync(engineDir, { recursive: true, encoding: 'utf8' })) {
      if (!rel.endsWith('.rs')) continue
      const src = readFileSync(join(engineDir, rel), 'utf8')
      for (const block of [...src.matchAll(/ToolBehavior\s*\{([\s\S]*?)\}/g)].map((m) => m[1])) {
        if (!/file_mutating:\s*true/.test(block)) continue
        const op = /op:\s*Some\("([^"]+)"\)/.exec(block)?.[1]
        if (op) ops.add(op)
      }
    }
    // 抠空了就是解析崩了（Rust 侧改了写法），必须变红而不是"零个 op 全部通过"
    expect(ops.size, '没能从 Rust 源里解析出任何文件变更工具的 op').toBeGreaterThanOrEqual(4)
    for (const op of ops) {
      expect(CHANGE_OP_LABELS[op], `op ${op} 缺中文标签（文件改动区会显示裸码）`).toBeTruthy()
    }
  })

  /**
   * 行号分「改前 / 改后」两套是因为撤销按**改后**行号定位，而块与块之间会互相挪行，所以标签必须把
   * 「这个行号是改前还是改后」写出来——只给一个数字，用户拿去当前文件里对是找不到的。
   */
  it('三类块各说各的行号口径', () => {
    expect(hunkLabel({ oldStart: 0, old: [], newStart: 0, new: ['a\n', 'b\n'] })).toBe(
      '新增 2 行（改后第 1 行起）',
    )
    expect(hunkLabel({ oldStart: 2, old: ['x\n'], newStart: 2, new: [] })).toBe(
      '删除 1 行（改前第 3 行起）',
    )
    expect(hunkLabel({ oldStart: 1, old: ['b\n'], newStart: 1, new: ['B\n', 'C\n'] })).toBe(
      '替换 1 行为 2 行（改前第 2 行起）',
    )
  })

  /**
   * 真机点验（WebView2 CDP）看见的实际缺陷：三个小文件共 83 字节，
   * 运行前快照那行显示成「3 个文件 / 0 KB」，读起来像快照是空的、回退不管用。
   */
  it('快照体积小于 1 KB 时照实报字节，不四舍五入成 0 KB', () => {
    expect(snapshotBytes(83)).toBe('83 B')
    expect(snapshotBytes(0)).toBe('0 B')
    expect(snapshotBytes(1023)).toBe('1023 B')
    expect(snapshotBytes(1024)).toBe('1 KB')
    expect(snapshotBytes(1048576)).toBe('1.0 MB')
    expect(snapshotBytes(undefined)).toBe('')
  })

  /**
   * `hunks_json` 的键名两边各写一份（Rust serde 生成、TS 接口声明），手抄必漂。
   *
   * 漂了的真实症状（2026-12-03 经 WebView2 CDP 真点出来）：文件改动区展开一块显示
   * 「改前第 **NaN** 行起」——Rust 输出 `old_start`、TS 读 `oldStart`，`undefined + 1` 就是 NaN。
   * tsc 与 cargo 都查不出来：`safeParse` 的返回值是**断言**成某个形状的，不是校验出来的。
   * 所以两边都从源码抠：Rust 的字段名 + 它有没有 `rename_all`，对上 TS 接口的键名。
   */
  it('hunks_json 的键名两边对得上（Rust serde 与 TS 接口都从源码抠）', () => {
    const here = dirname(fileURLToPath(import.meta.url))
    const rs = readFileSync(join(here, '../../../src-tauri/src/agent/change.rs'), 'utf8')
    const ts = readFileSync(join(here, '../../core/mapper/agent-change-mapper.ts'), 'utf8')

    const rustKeys = (name: string): string[] => {
      const at = rs.indexOf(`pub struct ${name} {`)
      expect(at, `change.rs 里找不到 pub struct ${name}`).toBeGreaterThan(-1)
      const body = rs.slice(at).split('\n}')[0]
      const fields = [...body.matchAll(/^\s*pub (\w+):/gm)].map((m) => m[1])
      expect(fields.length, `没能从 change.rs 抠出 ${name} 的字段`).toBeGreaterThan(0)
      const derives = rs.slice(rs.lastIndexOf('#[derive', at), at)
      return derives.includes('rename_all = "camelCase"')
        ? fields.map((f) => f.replace(/_(\w)/g, (_s, c) => c.toUpperCase()))
        : fields
    }
    const tsKeys = (name: string): string[] => {
      const body = new RegExp(`export interface ${name} \\{([\\s\\S]*?)\\n\\}`).exec(ts)?.[1] ?? ''
      const keys = [...body.matchAll(/^\s{2}(\w+)\??:/gm)].map((m) => m[1])
      expect(keys.length, `没能从 mapper 抠出 ${name} 的键`).toBeGreaterThan(0)
      return keys
    }

    expect(rustKeys('Hunk').sort(), 'Rust serde 输出的键与 TS ChangeHunk 不一致').toEqual(
      tsKeys('ChangeHunk').sort(),
    )
    expect(rustKeys('ChangePayload').sort(), 'Rust serde 输出的键与 TS ChangePayload 不一致').toEqual(
      tsKeys('ChangePayload').sort(),
    )
  })

  /**
   * 对账判据不成立时，界面要说的是人话而不是 `usageWithinLedger` 这种字段名。
   * 键集从 `run-cost.ts` 的 `checks` 声明里抠，不手抄：那边加一条判据、这边漏配标签，
   * 失败信息就退化成用户读不懂的代号；反过来标签表留着已删的判据也一样是骗人
   * （`tokenUpdateMatchesUsage` 就是这轮被删掉的那条——它会在正常被取消的运行上报假红）。
   */
  it('每条对账判据都有人读名字（键集取自 run-cost.ts，双向比对）', () => {
    const src = readFileSync(
      join(hereDir, '../../core/mapper/run-cost.ts'),
      'utf8',
    )
    const block = /checks: \{([\s\S]*?)\n {2}\}/.exec(src)?.[1] ?? ''
    const keys = [...block.matchAll(/^\s{4}(\w+)\??:/gm)].map((m) => m[1])
    expect(keys.length, '没能从 run-cost.ts 抠出 checks 的键').toBeGreaterThanOrEqual(3)
    for (const k of keys) {
      expect(COST_CHECK_LABELS[k], `判据 ${k} 缺人读名字`).toBeTruthy()
    }
    for (const k of Object.keys(COST_CHECK_LABELS)) {
      expect(keys, `标签表还挂着已不存在的判据 ${k}`).toContain(k)
    }
  })
})

/**
 * T5-c 断点续跑的读侧口径。
 *
 * 这一节守的是同一件事的两面：后端把"能不能续、为什么不能"算清楚了，
 * 读侧只要有一次自己猜、漏配一条文案，用户看到的就又回到"点了才知道行不行"。
 */
describe('断点续跑（T5-c）读侧口径', () => {
  const here = dirname(fileURLToPath(import.meta.url))
  const commands = () =>
    readFileSync(join(here, '../../../src-tauri/src/agent/commands.rs'), 'utf8')

  /** 与终态原因同一手法：清单从 Rust 源里抠，手抄的那份永远绿。 */
  it('每个「续不了」的原因码都有中文标签（清单取自 commands.rs 源码）', () => {
    const block = /pub mod resume_block \{([\s\S]*?)\n\}/.exec(commands())?.[1] ?? ''
    const codes = [...block.matchAll(/pub const \w+: &str = "([^"]+)"/g)].map((m) => m[1])
    expect(codes.length, '没能从 commands.rs 里解析出 resume_block 常量').toBeGreaterThanOrEqual(8)
    for (const c of codes) {
      expect(RESUME_BLOCK_LABELS[c], `原因码 ${c} 在前端没有中文标签（会显示成裸码）`).toBeTruthy()
    }
    // ALL 清单必须与实际常量一致（加档不进 ALL = 后端自己漏登记）
    const allBlock = /pub const ALL: &\[&str\] = &\[([\s\S]*?)\];/.exec(block)?.[1] ?? ''
    const listed = [...allBlock.matchAll(/\b([A-Z_]+)\b/g)].map((m) => m[1])
    expect(listed.length).toBe(codes.length)
    for (const name of listed) {
      const m = new RegExp(`pub const ${name}: &str = "([^"]+)"`).exec(block)
      expect(m, `ALL 里登记的 ${name} 在常量区找不到`).toBeTruthy()
      expect(codes).toContain(m![1])
    }
  })

  it('兜不住的原因原样暴露，不兜成「未知」', () => {
    expect(resumeBlockLabel('no_plan')).toContain('计划')
    expect(resumeBlockLabel('brand_new_block')).toBe('brand_new_block')
    expect(resumeBlockLabel(undefined)).toBe('—')
  })

  /**
   * 判别性：这两类"续不了"在用户那儿是完全不同的处境——
   * 一种是"这份计划已经不归你了"，一种是"其实没活要干了"。共用一句就等于没说。
   */
  it('计划被取代与步骤已跑完是两句不同的话', () => {
    expect(RESUME_BLOCK_LABELS.no_plan).toBeTruthy()
    expect(RESUME_BLOCK_LABELS.already_done).toBeTruthy()
    expect(RESUME_BLOCK_LABELS.no_plan).not.toBe(RESUME_BLOCK_LABELS.already_done)
    expect(RESUME_BLOCK_LABELS.still_active).not.toBe(RESUME_BLOCK_LABELS.not_interrupted)
  })

  /**
   * 可续终态的集合必须与后端同一条（`prepare_resume` 里那句
   * `status != BLOCKED && status != CANCELLED`）。放宽会造出"点了才报错"，
   * 收窄会让能续的行默默不给按钮——两种都是答案分叉。
   */
  it('前端认为可续的终态与后端判据一致', () => {
    const src = commands()
    const body = src.split('#[cfg(test)]')[0]
    const guard = body.indexOf('if status != st::BLOCKED && status != st::CANCELLED')
    expect(guard, '后端"只有 blocked / cancelled 才谈得上续跑"那条判据不在了').toBeGreaterThan(-1)
    expect([...RESUMABLE_STATUSES].sort()).toEqual(['blocked', 'cancelled'])
  })

  it('按钮只看后端结论，且不可续时写文字不写灰按钮', () => {
    const page = readFileSync(join(here, 'runs.tsx'), 'utf8')
    // 判据来源是 invoke 的结果，不是前端自己按 status 拼
    expect(page).toContain("invoke<RunResumeCheck>('check_run_resume'")
    expect(page).toContain('resume?.resumable &&')
    // 不允许出现"前端自己判能不能续"的形态（对 status 直接三元出按钮）
    expect(page).not.toMatch(/detail\.status === 'blocked'\s*&&\s*\(/)
    // 不可续 → 一句原因，而不是一个 disabled 的按钮
    expect(page).toContain('这次中断续不了')
    expect(page).toContain('resume.blockedDetail')
  })

  it('续跑行显示来源，且点了会真的起新运行', () => {
    const page = readFileSync(join(here, 'runs.tsx'), 'utf8')
    expect(page).toContain('detail.resumedFrom')
    expect(page).toContain("invoke<string>('resume_run'")
    expect(page).toContain('从断点继续')
    // 表行镜像也得有这一列，否则 `SELECT r.*` 拿回来了但类型里没有（tsc 查不出 SQL）
    const row = readFileSync(join(here, '../../types/database.d.ts'), 'utf8')
    expect(row).toContain('resumed_from: string | null')
  })
})
