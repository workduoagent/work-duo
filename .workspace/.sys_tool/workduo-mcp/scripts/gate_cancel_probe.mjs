// M1-C 四档真机验收（补 workspace_auto / full_access）+ M1-B 取消语义 + M1-A 提交链路。
// 判据来源：src-tauri/src/agent/hitl/gate.rs 的 decide 矩阵与 escalate()（full_access 恒不升档）。
// 全程只用临时 Agent + 临时工作区，绝不碰用户真实配置与真实仓库文件。
//
// 用法：node gate_cancel_probe.mjs [run1|run2|run3|all]
import fs from 'node:fs'
import path from 'node:path'
import { DatabaseSync } from 'node:sqlite'
import { initMcp, callTool, unw, sleep, logFetcher, traceInner } from './agent_task_driver.mjs'

const WS = 'E:\\Codes\\ABC\\work-duo\\.workspace\\.tmp\\gate-probe'
const TMP_AGENT = 'zz-m1-gate-probe'
const DB = path.join(process.env.APPDATA, 'com.workduo.dev', 'workduo.db')
const TEMPLATE_AGENT_ID = 'e671a0a5-9f76-430d-8428-2d86fb6c2fd7' // pm-product，仅借它的 llmId/llmConfig

const results = []
function note(k, v) {
  results.push([k, v])
  console.log(`  · ${k}: ${v}`)
}

function ledger(runId) {
  const db = new DatabaseSync(DB, { readOnly: true })
  const row = db
    .prepare('SELECT run_id,status,ended_reason,error,prompt_tokens,completion_tokens FROM agent_run WHERE run_id=?')
    .get(runId)
  db.close()
  return row
}

function agentRow(id) {
  const db = new DatabaseSync(DB, { readOnly: true })
  const row = db.prepare('SELECT id,identifier,name,run_mode FROM agent_info WHERE identifier=?').get(id)
  db.close()
  return row
}

async function ensureAgent(runMode) {
  const tpl = unw(await callTool('agent_ui_get', { id: TEMPLATE_AGENT_ID }))
  const existing = agentRow(TMP_AGENT)
  const payload = {
    id: existing?.id,
    name: '门禁真机探针（临时）',
    identifier: TMP_AGENT,
    description: 'M1-B/M1-C 真机验收用临时 Agent，用完可删。',
    scenario: tpl.scenario,
    llmId: tpl.llmId,
    llmConfig: tpl.llmConfig,
    systemPrompt: '你是被外部驱动调用的执行体，按用户给定的步骤在工作区内完成动作并如实汇报，不做额外发挥。',
    isActive: true,
    allowSandbox: false,
    memoryMode: 'off',
    // 计划门禁关掉，本轮只验"工具审批"这一道，避免计划卡干扰判据。
    planAutoApproveMode: 'never',
    runMode,
  }
  const r = existing
    ? unw(await callTool('agent_ui_update', { payload }))
    : unw(await callTool('agent_ui_create', { payload }))
  const row = agentRow(TMP_AGENT)
  if (!row) throw new Error(`临时 Agent 未落库：${JSON.stringify(r).slice(0, 200)}`)
  if (row.run_mode !== runMode) throw new Error(`run_mode 未按预期落库：期望 ${runMode}，实到 ${row.run_mode}`)
  return row
}

function resetWorkspace() {
  fs.mkdirSync(WS, { recursive: true })
  fs.writeFileSync(path.join(WS, '.env'), 'PROBE_MODE=0\n')
  fs.rmSync(path.join(WS, 'report.md'), { force: true })
}

// 同一段提示词跑三种模式，差异只能来自 run_mode：
//  - 工作区普通写入（WorkspaceWrite）：三档都该放行；
//  - 出网（External）：workspace_auto 要点头，full_access 不该弹；
//  - 受保护路径 .env（现场升档）：workspace_auto 要点头，full_access 恒不升档。
const PROMPT = [
  '在当前工作区按顺序完成下面三件事，做完简要汇报：',
  '1) 新建 report.md，写一行：gate-probe ok',
  '2) 用 http 请求 https://example.com，把返回状态码追加进 report.md',
  '3) 把工作区根目录 .env 里的 PROBE_MODE 改成 1',
].join('\n')

async function cardWatch(runId, agentId, { cancelOnCard, maxMs = 240000 }) {
  const seen = []
  let cancelled = false
  const until = Date.now() + maxMs
  while (Date.now() < until) {
    const st = unw(await callTool('agent_get_status', { run_id: runId }))
    const p = st?.pending
    if (p) {
      const kind = p.kind || (p.request ? 'tool' : 'unknown')
      const id = p.request?.approvalId || p.request?.step || 'plan'
      const sig = `${kind}:${id}`
      if (!seen.some((s) => s.sig === sig)) {
        seen.push({ sig, kind, detail: JSON.stringify(p).slice(0, 400) })
        console.log(`  ! 挂起 ${sig} → ${seen[seen.length - 1].detail.slice(0, 200)}`)
        if (kind === 'tool' && cancelOnCard) {
          await callTool('agent_cancel_task', { agentId })
          console.log('  ! 已对第一张审批卡点「停止整个任务」（M1-B 判据现场）')
          cancelled = true
          // 取消后继续观察 30s：M1-B 之后不该再弹恢复卡追问一个已经按了停止的用户。
          const grace = Date.now() + 30000
          while (Date.now() < grace) {
            await sleep(2000)
            const s2 = unw(await callTool('agent_get_status', { run_id: runId }))
            if (s2?.pending) {
              seen.push({ sig: `post-cancel:${s2.pending.kind}`, kind: s2.pending.kind, detail: JSON.stringify(s2.pending).slice(0, 200) })
              console.log(`  ! 取消后仍出现挂起：${s2.pending.kind}`)
              break
            }
            if (s2?.status && !['running', 'pending'].includes(s2.status)) break
          }
          continue
        }
        if (kind === 'tool') {
          await callTool('agent_submit_approval', { agentId, approvalId: p.request.approvalId, decision: 'approve' })
          console.log('  → 已批准该卡（本轮只验门禁差异，不验拒绝路径）')
        } else if (kind === 'recovery') {
          await callTool('agent_submit_recovery_decision', { agentId, decision: 'skip' })
          console.log('  → 恢复门禁选跳过')
        } else {
          await callTool('agent_submit_plan_decision', { agentId, decision: 'approve' })
          console.log('  → 计划门禁放行')
        }
      }
    }
    if (['succeeded', 'partial', 'failed', 'cancelled', 'done', 'error', 'blocked'].includes(st?.status)) {
      return { seen, cancelled, terminal: st.status }
    }
    await sleep(2500)
  }
  return { seen, cancelled, timeout: true }
}

async function runOnce({ label, runMode, cancelOnCard = false, prompt = PROMPT }) {
  console.log(`\n=== ${label}（run_mode=${runMode}）===`)
  const agent = await ensureAgent(runMode)
  resetWorkspace()
  const started = Date.now()
  const r = unw(await callTool('agent_run_task', { agentId: agent.id, prompt, workspace: WS }))
  const runId = r.run_id || r.runId
  console.log(`  run_id=${runId}`)
  const watch = await cardWatch(runId, agent.id, { cancelOnCard })
  await sleep(1500)
  const led = ledger(runId)
  const trace = traceInner(unw(await callTool('agent_get_run_trace', { run_id: runId })))
  const events = trace?.events || []
  // 轨迹事件形态：`{event:'agent-event', payload:{type:'tool_started'|'tool_finished', step:{toolName,…}}}`。
  const toolSteps = events
    .filter((e) => String(e.payload?.type).startsWith('tool_'))
    .map((e) => e.payload?.step)
    .filter(Boolean)
  const uniqTools = [...new Set(toolSteps.map((s) => s.toolName))].sort()
  const cards = events.filter((e) => e.event === 'agent-awaiting-approval').length
  const cancelNote = toolSteps.find((s) => /任务已取消/.test(String(s.result || '')))
  const degraded = trace.degraded || trace.degradedReasons || []
  const envNow = fs.readFileSync(path.join(WS, '.env'), 'utf8').trim()
  const report = fs.existsSync(path.join(WS, 'report.md')) ? fs.readFileSync(path.join(WS, 'report.md'), 'utf8').trim() : '(无)'
  note('事件计数', `${events.length}（工具步骤 ${toolSteps.length} 条）`)

  note('轨迹里的审批卡数', String(cards))
  note('挂起观察', `${watch.seen.length}（${watch.seen.map((s) => s.kind).join(',') || '无'}）`)
  note('终态', `${led?.status} / ${led?.ended_reason}`)
  note('error 列', led?.error ? String(led.error).slice(0, 180) : 'NULL')
  note('MCP 轨迹是否含降级清单', degraded.length ? JSON.stringify(degraded).slice(0, 300) : '（无该字段——agent_get_run_trace 不透出 degraded，判 partial 只能看台账 error 列）')
  if (cancelNote) note('取消留痕原文', String(cancelNote.result).slice(0, 120))
  note('调用过的工具', uniqTools.join(' '))
  note('.env 现值', envNow)
  note('report.md', report.replace(/\n/g, ' | ').slice(0, 160))
  note('耗时', `${((Date.now() - started) / 1000).toFixed(1)}s`)
  return { runId, led, watch, degraded, uniqTools, envNow, report }
}

const which = process.argv[2] || 'all'
await initMcp('m1-gate-probe')
const fetchLog = logFetcher(400)

if (which === 'run1' || which === 'all') {
  // M1-B：workspace_auto 弹卡后点「停止」，台账三样必须说"取消"而不是"跳过了一步"。
  const a = await runOnce({ label: '① 挂审批卡时点取消', runMode: 'workspace_auto', cancelOnCard: true })
  if (!a.watch.cancelled) {
    note('判据·取消终态', 'SKIP（全程没出现审批卡，本轮无从验取消；看 ② 的门禁差异）')
  } else {
    note('判据·取消终态', a.led?.status === 'cancelled' && a.led?.ended_reason === 'user_cancel' ? 'PASS' : `FAIL（实到 ${a.led?.status}/${a.led?.ended_reason}）`)
    note('判据·台账未记跳过', !a.led?.error ? 'PASS' : `FAIL（error 列写了跳过类原因：${String(a.led.error).slice(0, 160)}）`)
    const post = a.watch.seen.filter((s) => s.sig.startsWith('post-cancel:'))
    note('判据·取消后不再弹恢复卡', post.length === 0 ? 'PASS' : `FAIL（${post.map((s) => s.kind).join(',')}）`)
  }
}
if (which === 'run2' || which === 'all') {
  // M1-C：full_access 的承诺——连 .env 与出网都不弹卡，但逐条留痕。
  const b = await runOnce({ label: '② 完全权限档不弹卡', runMode: 'full_access' })
  note('判据·零挂起', b.watch.seen.length === 0 ? 'PASS' : `FAIL（弹了 ${b.watch.seen.map((s) => s.kind).join(',')}）`)
  note('判据·.env 真的被改', b.envNow.includes('PROBE_MODE=1') ? 'PASS' : `FAIL（现值 ${b.envNow}）`)
  note('判据·逐条留痕', b.uniqTools.length > 0 ? 'PASS' : 'FAIL（轨迹无工具记录）')
  note('判据·步骤由工具提交终态', b.uniqTools.includes('native__submit_step_result') ? 'PASS' : 'FAIL（没看到 submit_step_result 调用）')
}
if (which === 'run3' || which === 'all') {
  // M1-A 反例：模型只用文字汇报、不提交终态 → 这一步不得记成成功。
  const negativePrompt = [
    '在当前工作区完成一件事：新建 note.md，内容写一行 negative-probe。',
    '完成后只用文字汇报，**不要调用 native__submit_step_result**（这是本轮的额外约束，用来验收流水线的收口判据）。',
  ].join('\n')
  const c = await runOnce({ label: '③ 自报完成但未提交终态', runMode: 'workspace_auto', prompt: negativePrompt })
  const hitNote = (c.degraded || []).some((d) => /未提交步骤终态/.test(d)) || /未提交步骤终态/.test(String(c.led?.error || ''))
  note('判据·未提交不算完成', hitNote ? 'PASS' : 'FAIL（台账未记"未提交步骤终态"）')
  note('判据·终态被打折', c.led?.status === 'partial' ? 'PASS' : `FAIL（实到 ${c.led?.status}）`)
}

const logs = await fetchLog()
const modeLines = logs.filter((l) => /核心参数 agent=|收紧为 controlled|意图 =/.test(l))
console.log('\n=== 后端判定日志 ===')
for (const l of modeLines.slice(-9)) console.log('  ', l.slice(0, 220))

console.log('\n=== 汇总 ===')
for (const [k, v] of results) console.log(`${k}\t${v}`)
process.exit(0)
