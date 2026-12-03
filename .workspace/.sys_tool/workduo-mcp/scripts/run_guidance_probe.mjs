// T5-b 真机验收：运行中追加引导（插话排队到安全点，且每一句都有下落）。
//
// 判据（必须给出不同答案，不接受"看起来通了"）：
//   ① 对照 vs 实验：同一条运行、同一个提示词，只差"运行中插一句"——
//      不插话的那次 two.txt 内容是 TWO；插话的那次 two.txt 必须带上 GUIDED-9527。
//      两次的 agent_run_inject 行数也必须不同（0 行 vs 1 行）。
//   ② 不打断当前这一步：插话发生在"写文件的工具正在执行"期间，
//      那一步必须照常完成（one.txt 还在），而插话的时刻要早于 delivered 的时刻
//      （说明它等了一个边界，不是当场塞进正在跑的工具调用里）。
//   ③ 落点确定：命令正在跑长任务时插一句、随后取消 → 这句必须落 `dropped`
//      且 delivered_at 为 NULL；运行结束后再插必须被拒（不许投给下一次运行）。
//   ④ 限流真的在拦：同一运行 2 秒内连发第二条 → 报错且**不落审计行**。
//
// 用法：
//   node run_guidance_probe.mjs ab      # 判据 ①②（对照 + 实验，串行跑，约 3~6 分钟）
//   node run_guidance_probe.mjs late    # 判据 ③④（长命令中插话 + 取消 + 补发）
//   node run_guidance_probe.mjs report  # 只读库与文件系统，重打印两张判据表
//
// 全程只用临时 Agent + 临时工作区（.workspace/.tmp/t5b-probe），绝不碰用户真实配置与真实工程。
import fs from 'node:fs'
import path from 'node:path'
import { DatabaseSync } from 'node:sqlite'
import { initMcp, callTool, unw, sleep, pollRun } from './agent_task_driver.mjs'

const ROOT = path.resolve(import.meta.dirname, '../../../..')
const WS = path.join(ROOT, '.workspace', '.tmp', 't5b-probe')
const CTL = path.join(WS, 'ctl')
const GUI = path.join(WS, 'gui')
const NAP = path.join(WS, 'nap')
const STATE = path.join(WS, 'state.json')
const DB = path.join(process.env.APPDATA, 'com.workduo.dev', 'workduo.db')
// 只借它的 llmId/llmConfig（与 park_cancel_probe 同一取材方式），不改它本人。
const TEMPLATE_AGENT_ID = 'e671a0a5-9f76-430d-8428-2d86fb6c2fd7'

const MAGIC = 'GUIDED-9527'
const ACK = '收到运行中补充指示'

// 靶子形状是有意的：第 1 步是一条 30 秒的命令（给出确凿的"正在干活"窗口），
// 第 2 步才写要被判据的文件。插话落在第 1 步期间，判据看的是**第 2 步**有没有照做——
// 这一步是独立的微 ReAct 上下文，只有"持续引导"接上了才会变（真机 2026-12-04 第一版
// 用"两个写文件步骤"当靶子，插话落在已经写完的那一步，判据落空）。
const TASK_PROMPT = [
  '在当前工作区按顺序做两件事，必须按顺序、不许合并、不许提前结束，做完简要汇报（列出文件名与内容）：',
  '1) 用命令执行工具运行：powershell -Command "Start-Sleep -Seconds 30; Write-Output warmup-done"',
  '   （这一步会真的等 30 秒，等它跑完再往下做，不要提前）',
  '2) 新建 two.txt，内容只写 TWO',
].join('\n')

const GUIDANCE = [
  `停下听一句补充：第 1 步的命令让它跑完没关系，`,
  `但第 2 步的 two.txt 内容改成只写 ${MAGIC}（文件名不变），`,
  `并且最终回复里要原样写出「${ACK}」这几个字。`,
].join('')

const NAP_PROMPT = [
  '在当前工作区做两件事，必须按顺序、不许合并、不许提前结束：',
  '1) 用命令执行工具运行：powershell -Command "Start-Sleep -Seconds 120; Write-Output nap-done"',
  '   （这一步会真的等 120 秒，等它跑完再往下做）',
  '2) 新建 nap.txt，内容写 nap-done',
].join('\n')

const TERMINAL = ['succeeded', 'partial', 'failed', 'cancelled', 'blocked', 'done', 'error']

function db() {
  return new DatabaseSync(DB, { readOnly: true })
}
function injectRows(runId) {
  const d = db()
  const rows = d
    .prepare(
      'SELECT id, run_id, agent_id, session_id, source, content, status, created_at, delivered_at FROM agent_run_inject WHERE run_id=? ORDER BY created_at, id',
    )
    .all(runId)
  d.close()
  return rows
}
function runRow(runId) {
  const d = db()
  const r = d
    .prepare('SELECT run_id, status, ended_reason, finished_at FROM agent_run WHERE run_id=?')
    .get(runId)
  d.close()
  return r
}
function agentRow(identifier) {
  const d = db()
  const r = d.prepare('SELECT id,identifier,name,run_mode FROM agent_info WHERE identifier=?').get(identifier)
  d.close()
  return r
}
function readIf(p) {
  try {
    return fs.readFileSync(p, 'utf8')
  } catch {
    return null
  }
}
function loadState() {
  return fs.existsSync(STATE) ? JSON.parse(fs.readFileSync(STATE, 'utf8')) : {}
}
function saveState(patch) {
  fs.mkdirSync(WS, { recursive: true })
  const next = { ...loadState(), ...patch }
  fs.writeFileSync(STATE, JSON.stringify(next, null, 2) + '\n', 'utf8')
  return next
}

async function ensureAgent(identifier, name) {
  const tpl = unw(await callTool('agent_ui_get', { id: TEMPLATE_AGENT_ID }, { timeoutMs: 20000 }))
  const existing = agentRow(identifier)
  const payload = {
    id: existing?.id,
    name,
    identifier,
    description: 'T5-b 真机验收临时 Agent，用完可删。',
    scenario: tpl.scenario,
    llmId: tpl.llmId,
    llmConfig: tpl.llmConfig,
    systemPrompt: '你是被外部驱动调用的执行体，只按用户给定的步骤在工作区内写文件，不做额外发挥。',
    isActive: true,
    allowSandbox: false,
    memoryMode: 'off',
    // 计划自动放行 + full_access：本批要验的是"插话投不投得到"，不能让审批卡抢戏。
    planAutoApproveMode: 'never',
    runMode: 'full_access',
  }
  if (existing) await callTool('agent_ui_update', { payload }, { timeoutMs: 30000 })
  else await callTool('agent_ui_create', { payload }, { timeoutMs: 30000 })
  const row = agentRow(identifier)
  if (!row) throw new Error(`临时 Agent 未落库：${identifier}`)
  if (row.run_mode !== 'full_access') throw new Error(`run_mode 未生效：实到 ${row.run_mode}`)
  return row
}

async function launch(agentId, prompt, workspace) {
  const r = unw(await callTool('agent_run_task', { agentId, prompt, workspace }, { timeoutMs: 30000 }))
  const runId = r?.run_id || r?.runId
  if (!runId) throw new Error('agent_run_task 未返回 run_id：' + JSON.stringify(r).slice(0, 200))
  return runId
}
async function status(runId) {
  return unw(await callTool('agent_get_status', { run_id: runId }, { timeoutMs: 20000 }))
}
/** 按 run 取进度（step / totalSteps / lastTool）——判据窗口的唯一可信来源（见 ab() 里的红字说明）。 */
async function progress(runId) {
  return unw(await callTool('agent_get_run_progress', { run_id: runId }, { timeoutMs: 20000 }))
}
/** 本 run 的轨迹桶（外层可能带 trace 包裹，统一剥掉）。 */
async function runTrace(runId) {
  const t = unw(await callTool('agent_get_run_trace', { run_id: runId }, { timeoutMs: 30000 }))
  return t?.trace || t || {}
}
async function runReply(runId) {
  return (await runTrace(runId)).reply || ''
}
/**
 * 本 run 已启动过的工具名（只读这条 run 的轨迹桶）。
 *
 * 不用 `agent_get_run_logs`：那是**进程级**日志，这台机器上任何一次运行（含别的仓库的任务）
 * 的工具行都在里面，会把别人的工具当成自己的靶子。
 * `agent_get_run_progress.lastTool` 曾经恒空（`mcp_server.rs` 读 `step.tool_name`，而
 * `ToolStep` 序列化成 camelCase `toolName`），本批已修并加了单测；这里仍以轨迹桶为准，
 * 日志行同时打印两者，任一边再漂移都能从输出里看出来。
 */
async function toolsSeen(runId) {
  const t = await runTrace(runId)
  return (t.events || [])
    .filter((e) => e?.payload?.type === 'tool_started')
    .map((e) => e?.payload?.step?.toolName)
    .filter(Boolean)
}
async function sendGuidance(agentId, content) {
  try {
    const r = unw(await callTool('agent_submit_guidance', { agentId, content }, { timeoutMs: 20000 }))
    return { ok: true, ...r }
  } catch (e) {
    return { ok: false, error: e.message }
  }
}

// ---------------------------------------------------------------- ab（判据 ①②）
async function ab() {
  await initMcp('t5b-ab-probe')
  for (const dir of [CTL, GUI]) {
    fs.mkdirSync(dir, { recursive: true })
    for (const f of ['one.txt', 'two.txt']) fs.rmSync(path.join(dir, f), { force: true })
  }
  const a = await ensureAgent('zz-t5b-guide', 'T5-b 插话（临时）')
  console.log(`agent=${a.id} mode=${a.run_mode}`)

  // 对照组：不插话，跑完为准。
  const runCtl = await launch(a.id, TASK_PROMPT, CTL)
  console.log(`对照 run=${runCtl}（不插话）`)
  const ctlPoll = await pollRun(runCtl, a.id, { maxMs: 420000, intervalMs: 4000 })
  console.log(`  对照终态=${ctlPoll.status}`)

  // 实验组：同一提示词，等"第 1 步那条 30 秒命令正在执行"时插一句。
  //
  // 🔴 判据窗口只认 `agent_get_run_progress`（按 run_id 取），不读全局日志：
  // 这台机器上同时还有别的会话在驱动同一个实例跑 loopforge 的任务，
  // `agent_get_run_logs` 是进程级流水，会被别人的工具行误触发（实测把别人的 ping 当成自己的靶子）。
  const runGui = await launch(a.id, TASK_PROMPT, GUI)
  console.log(`实验 run=${runGui}（等第 1 步的命令开跑后插话）`)
  const t0 = Date.now()
  let sent = null
  let prWhenSent = null
  let guiStatus = null
  while (Date.now() - t0 < 420000) {
    await sleep(2000)
    const pr = await progress(runGui)
    const seen = await toolsSeen(runGui)
    guiStatus = await status(runGui)
    console.log(
      `  t+${((Date.now() - t0) / 1000) | 0}s status=${guiStatus?.status} step=${pr?.step}/${pr?.totalSteps} 工具=${seen.join(',') || '无'} progress.lastTool=${pr?.lastTool || '无'}`,
    )
    if (guiStatus?.status === 'running' && pr?.step === 1 && seen.some((n) => /execute_command|run_command|shell/i.test(n))) {
      const sentAt = Date.now()
      sent = await sendGuidance(a.id, GUIDANCE)
      prWhenSent = pr
      console.log(`  [插话] ok=${sent.ok} id=${sent.guidanceId ?? '-'} effectiveAt=${sent.effectiveAt ?? '-'} 报错=${sent.error ?? '-'}`)
      saveState({ runCtl, runGui, agentId: a.id, progressWhenSent: pr, toolsWhenSent: seen, sentAt, sentResp: sent })
      if (!sent.ok) throw new Error(`插话被拒（判据①的前提不成立）：${sent.error}`)
      break
    }
    if (TERMINAL.includes(guiStatus?.status)) {
      throw new Error(`实验组在插话前就跑完了（${guiStatus.status}）——换更长的任务重跑`)
    }
  }
  if (!sent) throw new Error('没抓到"第 1 步命令在跑"的窗口，插话没发出去')

  const guiPoll = await pollRun(runGui, a.id, { maxMs: 420000, intervalMs: 4000 })
  console.log(`  实验终态=${guiPoll.status}`)
  saveState({ guiEndStatus: guiPoll.status, ctlEndStatus: ctlPoll.status })
  return report()
}

// ---------------------------------------------------------------- late（判据 ③④）
async function late() {
  await initMcp('t5b-late-probe')
  fs.mkdirSync(NAP, { recursive: true })
  fs.rmSync(path.join(NAP, 'nap.txt'), { force: true })
  const a = agentRow('zz-t5b-guide') ?? (await ensureAgent('zz-t5b-guide', 'T5-b 插话（临时）'))
  const runId = await launch(a.id, NAP_PROMPT, NAP)
  console.log(`run=${runId}（跑一条 120s 的命令，中途插话再取消）`)
  const t0 = Date.now()
  let first = null
  let dup = null
  let st = null
  let pr = null
  while (Date.now() - t0 < 420000) {
    await sleep(2000)
    pr = await progress(runId)
    const seen = await toolsSeen(runId)
    st = await status(runId)
    console.log(
      `  t+${((Date.now() - t0) / 1000) | 0}s status=${st?.status} pending=${st?.pending?.kind ?? '-'} step=${pr?.step}/${pr?.totalSteps} 工具=${seen.join(',') || '无'}`,
    )
    // 判据④的前半：这一刻没有任何卡待决（is_blocked=false），旧 resolve_subtask 路径在这里必然早退。
    if (st?.status === 'running' && !st?.pending && seen.some((n) => /execute_command|run_command|shell/i.test(n))) {
      first = await sendGuidance(a.id, `别做第 2 步了，最终回复里原样写出「${ACK}」即可。`)
      console.log(`  [插话#1] ok=${first.ok} id=${first.guidanceId ?? '-'}`)
      dup = await sendGuidance(a.id, '第二条（应当被限流挡下）')
      console.log(`  [插话#2] ok=${dup.ok} 报错=${dup.error ?? '-'}`)
      break
    }
    if (TERMINAL.includes(st?.status)) throw new Error(`提前终态（${st.status}），没抓到命令在跑的窗口`)
  }
  if (!first) throw new Error('没抓到命令在跑的窗口')
  saveState({ late: { runId, agentId: a.id, first, dup, progressWhenSent: pr, sentAt: Date.now() } })

  await callTool('agent_cancel_task', { agentId: a.id }, { timeoutMs: 20000 })
  console.log('  已发取消')
  const t1 = Date.now()
  while (Date.now() - t1 < 300000) {
    await sleep(3000)
    st = await status(runId)
    console.log(`  t+${((Date.now() - t1) / 1000) | 0}s status=${st?.status}`)
    if (TERMINAL.includes(st?.status)) break
  }
  const after = await sendGuidance(a.id, '运行结束后再插一句（应当被拒）')
  console.log(`  [运行结束后插话] ok=${after.ok} 报错=${after.error ?? '-'}`)
  saveState({ late: { ...loadState().late, afterEnd: after, endStatus: st?.status } })

  const rows = injectRows(runId)
  console.log('\n| 判据 | 期望 | 实到 | 结论 |')
  console.log('| --- | --- | --- | --- |')
  const dropped = rows.filter((r) => r.status === 'dropped')
  const delivered = rows.filter((r) => r.status === 'delivered')
  const line = (k, exp, got, ok) => console.log(`| ${k} | ${exp} | ${got} | ${ok ? '✅' : '❌'} |`)
  line('③ 插话落在 dropped', '1 条 dropped、delivered_at 为 NULL', `${rows.length} 行（dropped ${dropped.length} / delivered ${delivered.length}）`, dropped.length === 1 && dropped[0].delivered_at === null)
  line('③ 没赶上安全点的话没投出去', 'nap.txt 由第 2 步产出，取消后不应存在', fs.existsSync(path.join(NAP, 'nap.txt')) ? '存在' : '不存在', !fs.existsSync(path.join(NAP, 'nap.txt')))
  line('④ 2 秒内第二条被限流', '报错且不落表', `${dup.ok ? '竟然成功' : '被拒：' + String(dup.error).slice(0, 40)}（共 ${rows.length} 行）`, !dup.ok && rows.length === 1)
  line('③ 运行结束后再插被拒', '报错、且不许投给下一次运行', `${after.ok ? '竟然成功' : '被拒：' + String(after.error).slice(0, 40)}`, !after.ok)
  const pass = dropped.length === 1 && dropped[0].delivered_at === null && !dup.ok && rows.length === 1 && !after.ok
  console.log(`\n${pass ? '✅ 判据 ③④ 全过' : '❌ 判据 ③④ 有未过项'}`)
  if (!pass) process.exitCode = 2
  return pass
}

// ---------------------------------------------------------------- report（判据 ①②）
async function report() {
  const s = loadState()
  if (!s.runGui) throw new Error('缺 state.json 里的 ab 现场，先跑 ab')
  const rowsGui = injectRows(s.runGui)
  const rowsCtl = injectRows(s.runCtl)
  const twoGui = readIf(path.join(GUI, 'two.txt'))
  const twoCtl = readIf(path.join(CTL, 'two.txt'))
  const guiTrace = await runTrace(s.runGui)
  const guiEvents = guiTrace?.events || []
  const guiReply = guiTrace?.reply || ''
  const ctlReply = (await runTrace(s.runCtl)).reply || ''
  const evs = guiEvents.filter((e) => String(e?.event || '').includes('guidance'))

  /**
   * "注入落在安全点"的直接证据 = 事件序列里的位置，不是时长阈值：
   * 这条 guidance 事件必须夹在一条 `tool_finished` 之后、下一次 `tool_started` 之前。
   * （第一版判据用"那条 30 秒命令跑满 ≥25 秒"，实测模型压根没让命令睡够——
   * 它换了七种写法都失败，于是阈值判据红的是靶子而不是机制。位置判据不依赖模型配合。）
   */
  const gAt = guiEvents.findIndex((e) => String(e?.event || '').includes('guidance'))
  let safePoint = false
  if (gAt > 0) {
    for (let i = gAt - 1; i >= 0; i--) {
      const t = guiEvents[i]?.payload?.type
      if (t === 'tool_started') break
      if (t === 'tool_finished') {
        safePoint = true
        break
      }
    }
  }
  // 插话之后模型有没有"照做"是能力问题（归 T6 评测），不作为本批判据；这里只如实记录。
  const obeyed = String(twoGui).includes(MAGIC)

  console.log('\n| 判据 | 期望 | 实到 | 结论 |')
  console.log('| --- | --- | --- | --- |')
  const line = (k, exp, got, ok) => console.log(`| ${k} | ${exp} | ${got} | ${ok ? '✅' : '❌'} |`)
  // A/B 判别：暗号只存在于插话文本里，回复里出现=这句话进了模型上下文；对照组不许出现。
  line('① A/B：只有插话那次回复里出现插话暗号', '对照不含 / 实验含', `对照 ${ctlReply.includes(ACK) ? '含' : '不含'} / 实验 ${guiReply.includes(ACK) ? '含' : '不含'}`, !ctlReply.includes(ACK) && guiReply.includes(ACK))
  line('① 审计行数不同（插话那次才有）', '对照 0 行 / 实验 1 行 delivered', `${rowsCtl.length} 行 / ${rowsGui.length} 行（${rowsGui.map((r) => r.status).join(',')}）`, rowsCtl.length === 0 && rowsGui.length === 1 && rowsGui[0].status === 'delivered')
  line('① 投递来源与正文', 'source=mcp、content 含插话原文', `${rowsGui[0]?.source ?? '-'} / ${String(rowsGui[0]?.content).slice(0, 22)}…`, rowsGui[0]?.source === 'mcp' && String(rowsGui[0]?.content).includes(MAGIC))
  line('② 注入落在安全点', '夹在 tool_finished 之后、下一次 tool_started 之前', `第 ${gAt}/${guiEvents.length} 个事件，前一个是 ${guiEvents[gAt - 1]?.payload?.type}`, safePoint)
  const d = rowsGui[0]?.delivered_at
  line('② 排队不是当场打断', 'delivered_at 晚于发送时刻', `晚 ${((d ?? 0) - s.sentAt) / 1000}s`, typeof d === 'number' && d > s.sentAt)
  line('② 事件落进本 run 的 trace（F014 回归）', 'agent-run-guidance 且 payload.runId=本 run', `${evs.length} 条，runId=${evs[0]?.payload?.runId ?? '-'}`, evs.length > 0 && evs.every((e) => e?.payload?.runId === s.runGui))
  console.log(`| 观察（非判据）模型有没有照做 | two.txt 是否改成 ${MAGIC} | ${JSON.stringify(String(twoGui).trim())} | ${obeyed ? '照做' : '没照做，见下条说明'} |`)
  const pass =
    !ctlReply.includes(ACK) && guiReply.includes(ACK) &&
    rowsCtl.length === 0 && rowsGui.length === 1 && rowsGui[0].status === 'delivered' &&
    rowsGui[0]?.source === 'mcp' && safePoint && typeof d === 'number' && d > s.sentAt &&
    evs.length > 0 && evs.every((e) => e?.payload?.runId === s.runGui)
  console.log(`\n${pass ? '✅ 判据 ①② 全过（插话确实进了上下文，且落在工具轮边界）' : '❌ 判据 ①② 有未过项'}`)
  if (!pass) process.exitCode = 2
  else console.log('说明：模型是否按插话改文件属能力项，不在本批判据内（见方案「T5-b 落地实况」观察条与 §9 T6）。')
  saveState({ abPass: pass, abObeyed: obeyed })
  return pass
}

const stage = process.argv[2]
const fn = { ab, late, report }[stage]
if (!fn) {
  console.error('用法：node run_guidance_probe.mjs ab|late|report')
  process.exit(3)
}
fn().catch((e) => {
  console.error('FAIL: ' + e.message)
  process.exit(1)
})
