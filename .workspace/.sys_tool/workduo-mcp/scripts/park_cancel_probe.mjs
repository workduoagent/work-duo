// T5-a 真机验收：park 状态可见（P1）+ 提前收尾留材料（P2）。
//
// 判据来自值守手册 §2.1，**不接受"看起来对了"**：
//   A  弹审批卡不点 → 直接杀进程 → 重启后必须是 `blocked` + `orphaned_awaiting`；
//   B  不弹卡（full_access）中途杀进程 → 必须仍是 `blocked` + `orphaned`；
//      🔴 A 与 B 的两个终态必须不相等，相等就是这条没过（P1 还在）。
//   C  挂起期间 `agent_get_status` 就要报 `awaiting_decision`（台账可见 ≠ 观测面可见，两处都要）；
//   D  取消一条复合运行 → `raw_messages_json` 与 `plan_steps` 必须非空（P2）。
//
// 用法（次序就是验收次序，杀进程由外层 shell 做，脚本自己不当自己的宿主）：
//   node park_cancel_probe.mjs stage1     # 起 A（等卡）+ B（干活），确认 A 已 park、B 未 park，落 state.json
//   <外层 kill work-duo.exe 并重启 dev 实例>
//   node park_cancel_probe.mjs verdict    # 只读库，判 A/B 两个终态是否相等
//   node park_cancel_probe.mjs cancel     # 场景 D：跑到一半取消，查轮次材料
//
// 全程只用临时 Agent + 临时工作区（.workspace/.tmp/park-probe），绝不碰用户真实配置。
import fs from 'node:fs'
import path from 'node:path'
import { DatabaseSync } from 'node:sqlite'
import { initMcp, callTool, unw, sleep, logFetcher } from './agent_task_driver.mjs'

const ROOT = path.resolve(import.meta.dirname, '../../../..')
const WS = path.join(ROOT, '.workspace', '.tmp', 'park-probe')
const STATE = path.join(WS, 'state.json')
const DB = path.join(process.env.APPDATA, 'com.workduo.dev', 'workduo.db')
// 只借它的 llmId/llmConfig（与 gate_cancel_probe 同一取材方式），不改它本人。
const TEMPLATE_AGENT_ID = 'e671a0a5-9f76-430d-8428-2d86fb6c2fd7'

const CARD_PROMPT = [
  '在当前工作区按顺序做两件事，做完简要汇报：',
  '1) 新建 note.txt，写一行 park-probe ok',
  '2) 把工作区根目录 .env 里的 PROBE_MODE 改成 2（这一步必须用文件编辑工具做）',
].join('\n')

const BUSY_PROMPT = [
  '在当前工作区按顺序做四件事，每件都要真的写文件，做完简要汇报：',
  '1) 新建 a.txt 写 A；2) 新建 b.txt 写 B；3) 新建 c.txt 写 C；4) 新建 d.txt 写 D',
].join('\n')

const CANCEL_PROMPT = [
  '在当前工作区按顺序做三件事，每件都要真的写文件，做完简要汇报：',
  '1) 新建 one.txt 写一；2) 新建 two.txt 写二；3) 新建 three.txt 写三',
].join('\n')

function db() {
  return new DatabaseSync(DB, { readOnly: true })
}
function runRow(runId) {
  const d = db()
  const r = d.prepare('SELECT run_id,status,ended_reason,error,round_id,finished_at FROM agent_run WHERE run_id=?').get(runId)
  d.close()
  return r
}
function roundRow(roundId) {
  const d = db()
  const r = d
    .prepare(
      'SELECT id, raw_messages_json, plan_steps, assistant_answer, tool_calls_summary, end_time FROM agent_conversation_round WHERE id=?',
    )
    .get(roundId)
  d.close()
  return r
}
function agentRow(identifier) {
  const d = db()
  const r = d.prepare('SELECT id,identifier,name,run_mode FROM agent_info WHERE identifier=?').get(identifier)
  d.close()
  return r
}

function resetWorkspace() {
  fs.mkdirSync(WS, { recursive: true })
  fs.writeFileSync(path.join(WS, '.env'), 'PROBE_MODE=1\n')
  for (const f of ['note.txt', 'a.txt', 'b.txt', 'c.txt', 'd.txt', 'one.txt', 'two.txt', 'three.txt']) {
    fs.rmSync(path.join(WS, f), { force: true })
  }
}

async function ensureAgent(identifier, runMode, name) {
  const tpl = unw(await callTool('agent_ui_get', { id: TEMPLATE_AGENT_ID }, { timeoutMs: 20000 }))
  const existing = agentRow(identifier)
  const payload = {
    id: existing?.id,
    name,
    identifier,
    description: 'T5-a 真机验收临时 Agent，用完可删。',
    scenario: tpl.scenario,
    llmId: tpl.llmId,
    llmConfig: tpl.llmConfig,
    systemPrompt: '你是被外部驱动调用的执行体，只按用户给定的步骤在工作区内写文件，不做额外发挥。',
    isActive: true,
    allowSandbox: false,
    memoryMode: 'off',
    // 计划门禁关掉：A 要验的是"工具审批卡"，别让计划卡抢戏（它同样会 park，但不是本判据的靶子）。
    planAutoApproveMode: 'never',
    runMode,
  }
  if (existing) await callTool('agent_ui_update', { payload }, { timeoutMs: 30000 })
  else await callTool('agent_ui_create', { payload }, { timeoutMs: 30000 })
  const row = agentRow(identifier)
  if (!row) throw new Error(`临时 Agent 未落库：${identifier}`)
  if (row.run_mode !== runMode) throw new Error(`run_mode 未生效：期望 ${runMode} 实到 ${row.run_mode}`)
  return row
}

async function launch(agentId, prompt) {
  const r = unw(await callTool('agent_run_task', { agentId, prompt, workspace: WS }, { timeoutMs: 30000 }))
  const runId = r?.run_id || r?.runId
  if (!runId) throw new Error('agent_run_task 未返回 run_id：' + JSON.stringify(r).slice(0, 200))
  return runId
}

async function status(runId) {
  return unw(await callTool('agent_get_status', { run_id: runId }, { timeoutMs: 20000 }))
}

// ---------------------------------------------------------------- stage1
async function stage1() {
  await initMcp('t5a-park-probe')
  resetWorkspace()
  const a = await ensureAgent('zz-t5a-parked', 'workspace_auto', 'T5-a 等卡（临时）')
  const b = await ensureAgent('zz-t5a-busy', 'full_access', 'T5-a 干活（临时）')
  console.log(`A agent=${a.id} mode=${a.run_mode}（会弹 .env 升档卡）`)
  console.log(`B agent=${b.id} mode=${b.run_mode}（full_access 恒不弹卡）`)

  let runB = await launch(b.id, BUSY_PROMPT)
  console.log(`B run=${runB} 已起`)
  const runA = await launch(a.id, CARD_PROMPT)
  console.log(`A run=${runA} 已起`)

  // 等 A 真的 park 上（卡已广播且台账翻了），同时确认 B 处于 running 而非挂起。
  const t0 = Date.now()
  let sawA = null
  let sawB = null
  while (Date.now() - t0 < 420000) {
    await sleep(3000)
    try {
      sawA = await status(runA)
      sawB = await status(runB)
    } catch (e) {
      console.log('  状态查询失败（实例可能已退出）：' + e.message.slice(0, 80))
      break
    }
    console.log(`  t+${((Date.now() - t0) / 1000) | 0}s A.status=${sawA?.status} pending=${sawA?.pending?.kind ?? '-'} | B.status=${sawB?.status} pending=${sawB?.pending?.kind ?? '-'}`)
    if (sawA?.status === 'awaiting_decision' && sawB?.status === 'running' && !sawB?.pending) break
    if (['succeeded', 'partial', 'failed', 'cancelled', 'blocked', 'done', 'error'].includes(sawA?.status)) {
      fs.writeFileSync(STATE, JSON.stringify({ runA, runB, failed: 'A 没停在审批卡上', sawA, sawB, at: new Date().toISOString() }, null, 2) + '\n', 'utf8')
      throw new Error(`A 没停在审批卡上（终态 ${sawA.status}），换提示词重试`)
    }
    if (['succeeded', 'partial', 'failed', 'cancelled', 'blocked', 'done', 'error'].includes(sawB?.status)) {
      // B 跑得太快就先补一条，保证"杀进程那一刻 B 正在干活"这个靶子成立
      console.log(`  ! B 已终态（${sawB.status}），重新起一条 B`)
      runB = await launch(b.id, BUSY_PROMPT)
      console.log('  B run=' + runB)
    }
  }

  // 判据 C：挂起期间对外报的就是 awaiting_decision（不是 running）
  const ok = sawA?.status === 'awaiting_decision'
  const state = { runA, runB, agentA: a.id, agentB: b.id, parkedStatus: sawA?.status, pendingKind: sawA?.pending?.kind ?? null, bStatusAtKill: sawB?.status, at: new Date().toISOString() }
  fs.writeFileSync(STATE, JSON.stringify(state, null, 2) + '\n', 'utf8')
  console.log('\n[判据 C] agent_get_status 在挂起期间报的 status：' + sawA?.status)
  console.log('[判据 C] 同时带出的 pending.kind：' + (sawA?.pending?.kind ?? '(无)'))
  console.log('[杀进程前的现场] B.status=' + sawB?.status + '（必须是 running，否则 B 那条不算"干活中被杀"）')
  console.log(`state → ${STATE}`)
  if (!ok) throw new Error('A 未进入 awaiting_decision，判据 C 不成立（别继续往下跑）')
  if (sawB?.status !== 'running') throw new Error('B 不在 running，判据 B 的靶子不成立（重跑 stage1）')
  console.log('\n✅ 现场就绪：现在可以杀 work-duo.exe 并重启实例，然后跑 `node park_cancel_probe.mjs verdict`')
}

// ---------------------------------------------------------------- busy
// 场景 B：要的是"杀进程那一刻它正在干活（而不是在等人）"。
// 靶子不能靠"任务步数多"碰运气（上一版 6 个文件的任务 11 次采样内就跑完了，判据落空）。
// 这里让 Agent 真的执行一条 150s 的 sleep 命令：日志里出现"执行工具 native__execute_command"
// 且状态仍是 running，就是**确凿的在干活**——然后外层杀进程。
const NAP_PROMPT = [
  '在当前工作区做两件事，必须按顺序、不许合并、不许提前结束：',
  '1) 用命令执行工具运行：powershell -Command "Start-Sleep -Seconds 150; Write-Output nap-done"',
  '   （这一步会真的等 150 秒，等它跑完再往下做）',
  '2) 新建 nap.txt，内容写 nap-done',
].join('\n')

async function busy() {
  await initMcp('t5a-busy-probe')
  const b = agentRow('zz-t5a-busy') ?? (await ensureAgent('zz-t5a-busy', 'full_access', 'T5-a 干活（临时）'))
  const logs = logFetcher(400)
  await logs() // 先把已有日志吞掉，只看本轮新增
  const runB = await launch(b.id, NAP_PROMPT)
  console.log(`B run=${runB}（full_access，跑一条 150s 的命令）`)
  const t0 = Date.now()
  let st = null
  let sawTool = false
  let toolName = ''
  while (Date.now() - t0 < 420000) {
    await sleep(2000)
    for (const l of await logs()) {
      const m = /tool_round: 执行工具 (\S+)/.exec(l)
      if (m) {
        sawTool = true
        toolName = m[1]
      }
    }
    st = await status(runB)
    console.log(`  t+${((Date.now() - t0) / 1000) | 0}s status=${st?.status} pending=${st?.pending?.kind ?? '-'} 已见工具=${sawTool ? toolName : '无'}`)
    if (st?.status === 'awaiting_decision') throw new Error('full_access 居然挂起了，B 的靶子不成立')
    // 命令在跑 = 这一刻进程被杀就是"干活中被杀"
    if (st?.status === 'running' && sawTool && /execute_command|run_command|shell/i.test(toolName)) break
    if (['succeeded', 'partial', 'failed', 'cancelled', 'blocked', 'done', 'error'].includes(st?.status)) {
      throw new Error(`B 提前结束（${st?.status}），没抓到"命令在跑"的窗口，重跑本命令`)
    }
  }
  const prev = fs.existsSync(STATE) ? JSON.parse(fs.readFileSync(STATE, 'utf8')) : {}
  const state = { ...prev, runB, bStatusAtKill: st?.status, bTool: toolName, busyAt: new Date().toISOString() }
  fs.writeFileSync(STATE, JSON.stringify(state, null, 2) + '\n', 'utf8')
  if (st?.status !== 'running') throw new Error(`杀进程前 B 不是 running（实到 ${st?.status}）`)
  console.log(`\n✅ B 正在执行 ${toolName}（status=running）→ 现在杀 work-duo.exe 再重启，然后跑 verdict`)
}

// ---------------------------------------------------------------- verdict
async function verdict() {
  if (!fs.existsSync(STATE)) throw new Error('缺 state.json，先跑 stage1')
  const s = JSON.parse(fs.readFileSync(STATE, 'utf8'))
  const A = runRow(s.runA)
  const B = runRow(s.runB)
  if (!A || !B) throw new Error(`库里找不到 run 行：A=${!!A} B=${!!B}`)
  const rows = [
    ['A 弹卡不点→杀进程', s.runA, A.status, A.ended_reason, A.finished_at ? '有' : '无'],
    ['B 不弹卡→中途杀进程', s.runB, B.status, B.ended_reason, B.finished_at ? '有' : '无'],
  ]
  console.log('\n| 场景 | run_id | status | ended_reason | finished_at |')
  console.log('| --- | --- | --- | --- | --- |')
  for (const r of rows) console.log(`| ${r[0]} | ${r[1].slice(-13)} | ${r[2]} | ${r[3]} | ${r[4]} |`)
  const same = A.status === B.status && A.ended_reason === B.ended_reason
  console.log(`\n[判据 A/B] 两个终态是否相等：${same ? '相等 ❌（P1 还在）' : '不相等 ✅'}`)
  console.log(`[判据 A] A 期望 blocked/orphaned_awaiting → 实到 ${A.status}/${A.ended_reason} ${A.status === 'blocked' && A.ended_reason === 'orphaned_awaiting' ? '✅' : '❌'}`)
  console.log(`[判据 B] B 期望 blocked/orphaned → 实到 ${B.status}/${B.ended_reason} ${B.status === 'blocked' && B.ended_reason === 'orphaned' ? '✅' : '❌'}`)
  if (same || A.ended_reason !== 'orphaned_awaiting' || B.ended_reason !== 'orphaned') {
    console.log('\n❌ T5-a 判据未过')
    process.exitCode = 2
  } else {
    console.log('\n✅ T5-a 判据 A/B/C 全过')
  }
}

// ---------------------------------------------------------------- cancel
// 判据 D：取消一条复合运行 → raw_messages_json 与 plan_steps 必须非空，
// 且**内容要能证明是引擎在取消点回填的那一份**（正常收尾写的是"[任务规划…]"三条摘要，
// 不会出现"运行中止"字样；前端 terminal-bridge 也不会写这个词）。
async function cancel() {
  await initMcp('t5a-cancel-probe')
  resetWorkspace()
  const a = await ensureAgent('zz-t5a-cancel', 'full_access', 'T5-a 取消（临时）')
  const sid = unw(await callTool('agent_session_create', { payload: { agentIdentifier: a.identifier, sessionName: 't5a-cancel' } }, { timeoutMs: 20000 }))
  if (!sid?.id) throw new Error('agent_session_create 未返回 id：' + JSON.stringify(sid).slice(0, 160))
  const roundIndex = Date.now() % 100000
  const rd = unw(await callTool('agent_round_create', { payload: { sessionId: sid.id, roundIndex, userQuestion: CANCEL_PROMPT.slice(0, 60) } }, { timeoutMs: 20000 }))
  if (!rd?.id) throw new Error('agent_round_create 未返回 id：' + JSON.stringify(rd).slice(0, 160))
  const logs = logFetcher(400)
  await logs()
  const rt = unw(await callTool('agent_run_task', { agentId: a.id, prompt: CANCEL_PROMPT, sessionId: sid.id, roundId: rd.id, workspace: WS }, { timeoutMs: 30000 }))
  const runId = rt?.run_id || rt?.runId
  if (!runId) throw new Error('agent_run_task 未返回 run_id：' + JSON.stringify(rt).slice(0, 160))
  console.log(`run=${runId} round=${rd.id} session=${sid.id}`)

  // 等到"真的开跑了"（图里落过步骤 / 工具执行过）再点停止，否则测的是规划阶段取消。
  const t0 = Date.now()
  let st = null
  let saw = ''
  while (Date.now() - t0 < 300000) {
    await sleep(2000)
    for (const l of await logs()) {
      const m = /tool_round: 执行工具 (\S+)/.exec(l)
      if (m) saw = m[1]
    }
    st = await status(runId)
    const changes = traceHasStep(runId)
    console.log(`  t+${((Date.now() - t0) / 1000) | 0}s status=${st?.status} 改动台账=${changes} 已见工具=${saw || '无'}`)
    if (st?.status === 'running' && (saw || changes > 0)) break
    if (['succeeded', 'partial', 'failed', 'cancelled', 'blocked'].includes(st?.status)) break
  }
  console.log(`  取消前的现场：status=${st?.status} 工具=${saw || '（无，靠步骤判定）'}`)
  await callTool('agent_cancel_task', { agentId: a.id }, { timeoutMs: 20000 })
  let led = null
  const t1 = Date.now()
  while (Date.now() - t1 < 120000) {
    await sleep(2000)
    led = runRow(runId)
    if (led && led.status !== 'running' && led.status !== 'awaiting_decision') break
  }
  await sleep(3000)
  const R = roundRow(rd.id)
  const raw = String(R?.raw_messages_json ?? '')
  const plan = String(R?.plan_steps ?? '')
  console.log(`\n[判据 D] run 终态：${led?.status}/${led?.ended_reason}`)
  console.log(`[判据 D] raw_messages_json 长度=${raw.length} plan_steps 长度=${plan.length} assistant_answer 长度=${String(R?.assistant_answer ?? '').length} end_time=${R?.end_time ?? 'null'}`)
  console.log('  raw 前 700 字：' + raw.slice(0, 700).replace(/\n/g, '⏎'))
  console.log('  plan_steps：' + plan.slice(0, 400))
  const filledByEngine = raw.includes('运行中止')
  const okD = raw.length > 0 && plan.length > 2 && led?.status === 'cancelled' && filledByEngine
  console.log(`  转录是引擎在取消点回填的那一份（含"运行中止"）：${filledByEngine ? '是 ✅' : '否 ❌'}`)
  console.log(okD ? '\n✅ 判据 D 过：取消的运行留下了计划 + 每步状态 + 中止原因' : '\n❌ 判据 D 未过')
  fs.writeFileSync(
    path.join(WS, 'cancel-evidence.json'),
    JSON.stringify({ runId, roundId: rd.id, finalRun: led, rawLen: raw.length, planLen: plan.length, filledByEngine, rawHead: raw.slice(0, 900) }, null, 2) + '\n',
    'utf8',
  )
  if (!okD) process.exitCode = 2
}

/** 轨迹里是否已出现步骤/工具事件（判断"真的开跑了"）。 */
function traceHasStep(runId) {
  try {
    const d = db()
    const n = d
      .prepare("SELECT COUNT(*) AS c FROM agent_run_change WHERE run_id = ?")
      .get(runId)?.c ?? 0
    d.close()
    return Number(n)
  } catch {
    return 0
  }
}

const cmd = process.argv[2]
if (cmd === 'stage1') await stage1()
else if (cmd === 'busy') await busy()
else if (cmd === 'verdict') await verdict()
else if (cmd === 'cancel') await cancel()
else {
  console.log('用法: node park_cancel_probe.mjs stage1|busy|verdict|cancel')
  process.exit(1)
}
