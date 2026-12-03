// T5-c 真机验收：断点续跑（从断点接上、拒绝重复续、不可续要说得出原因）
// + 逐条报文落盘 + 轮次按归属收割。
//
// 判据形状照 T5-b 的规矩写：**两个现场必须能给出不同答案，且证据不依赖模型自愿配合**。
//   ① 中断的那次能续：check → resumable，且 doneSteps/pendingTitles 与图里的步骤实况一致。
//      续出来的新运行：台账 resumed_from 指回旧 run；旧 run 已闭环那一步**没被重做**
//      （那个文件的 mtime 与内容逐字节不变），未完成的步骤被做完。
//   ② 同一个 run_id 撞两次：续跑之前 check 说 resumable，之后必须改口 already_resumed。
//      （只测"不可续"或只测"能续"都算不上一条判据。）
//   ③ 四类"续不了"的处境给出四个不同的码：already_resumed / no_session / not_interrupted
//      / no_agent。挤成同一个码就等于没说为什么。
//   ④ 逐条报文真的落盘：新跑的这条运行，agent_get_run_trace 里必须有
//      agent-subtask-transcript，且 messages 里出现 role="tool"（3 条合成摘要那种形状
//      永远不可能有 tool 角色，这就是反证）。
//   ⑤ 两套收割器同纪律：一条运行**正在进行**时调 agent_sweep_orphan_rounds，
//      它自己那一轮的 end_time 必须仍是 NULL（改之前这条是无条件盖上时刻的）。
//
// 🔴 本探针第一轮（2026-12-04 04:37）跑出来的两个"红的是代码不是判据"：
//   - ①c 当时**假绿**：one.txt 的 mtime 没变，看起来"已闭环那步没重做"，实际是模型自己
//     先 `path_exists` 发现文件在、就没再写。查 trace 里的 transcript 才看清 run2 真的
//     跑了 3 个步骤（t1 也在）。根因是 `graph.rs::find_task_node` 没过滤 obsolete，
//     `pre_completed` 被标到了被作废的旧节点上（F004 当年只在 `topo_ready` 修过这一类）。
//     已修 + 单测 `find_task_node_never_returns_the_superseded_node`（反向验证过：去掉
//     obsolete 过滤该测试立即红）。
//   - ④ 当时假红在探针自己：`agent_get_run_trace` 的返回是 {trace:{events}}，没剥一层。
//
// 用法：
//   node run_resume_probe.mjs            # 全流程（约 6~12 分钟，含两次真运行）
//   node run_resume_probe.mjs report     # 只读重打印判据表（吃 state.json + 库 + 图）
//
// 全程只用临时 Agent 与临时工作区（.workspace/.tmp/t5c-probe），绝不碰用户真实配置与真实工程。
import fs from 'node:fs'
import path from 'node:path'
import { DatabaseSync } from 'node:sqlite'
import { initMcp, callTool, unw, sleep, traceInner } from './agent_task_driver.mjs'

const ROOT = path.resolve(import.meta.dirname, '../../../..')
const WS = path.join(ROOT, '.workspace', '.tmp', 't5c-probe')
const STATE = path.join(WS, 'state.json')
const DB = path.join(process.env.APPDATA, 'com.workduo.dev', 'workduo.db')
// 只借它的 llmId/llmConfig（与 park_cancel_probe / run_guidance_probe 同一取材方式），不改它本人。
const TEMPLATE_AGENT_ID = 'e671a0a5-9f76-430d-8428-2d86fb6c2fd7'
// 库里现成的两类"不可续"现场（T5-a / T5-b 那两批留下的，只读不改）
// 库里现成的另外几类「续不了」现场（只读复用，不改它们）。
// 第一版拿 run-1796319825474-0 当 no_session 靶子，实测落 no_agent——
// 那个 T5-a 探针角色早已被删。判据红的是靶子选错，不是代码有洞，所以换靶子并留此记录。
const NO_SESSION_RUN = 'run-1796323861938-2' // blocked/orphaned，session_id NULL，角色还在
const NO_AGENT_RUN = 'run-1796319825474-0' // blocked/orphaned，但角色已被删
const SUCCEEDED_RUN = 'run-1796324120853-0' // succeeded

const AGENT_ID = 't5c-resume-probe'
const FILES = { one: path.join(WS, 'one.txt'), two: path.join(WS, 'two.txt'), three: path.join(WS, 'three.txt') }

const TASK_PROMPT = [
  '在当前工作区按顺序做三件事，必须按顺序、不许合并、不许跳过，做完简要汇报（列出文件名与内容）：',
  '1) 新建 one.txt，内容只写 ONE',
  '2) 新建 two.txt，内容只写 TWO',
  '3) 新建 three.txt，内容只写 THREE',
].join('\n')

function db() {
  return new DatabaseSync(DB, { readOnly: true })
}
function saveState(s) {
  fs.mkdirSync(WS, { recursive: true })
  fs.writeFileSync(STATE, JSON.stringify(s, null, 2))
}
function loadState() {
  return JSON.parse(fs.readFileSync(STATE, 'utf8'))
}

/** 读工作区实体图的节点（nodes.jsonl，后行覆盖前行 = 崩溃恢复口径，与 Rust 一致）。 */
function graphNodes(sessionId) {
  const f = path.join(WS, '.wd_mem', 'graph', 'nodes.jsonl')
  if (!fs.existsSync(f)) return []
  const merged = new Map()
  for (const line of fs.readFileSync(f, 'utf8').split('\n')) {
    const t = line.trim()
    if (!t) continue
    let n
    try {
      n = JSON.parse(t)
    } catch {
      continue
    }
    if (n.kind === 'task' && n.sessionId === sessionId) merged.set(n.id, n)
  }
  return [...merged.values()].sort((a, b) => (a.step ?? 0) - (b.step ?? 0))
}

function agentRow(identifier) {
  const d = db()
  const r = d
    .prepare('SELECT id, identifier, name, run_mode, llm_id FROM agent_info WHERE identifier = ?')
    .get(identifier)
  d.close()
  return r
}

async function ensureAgent() {
  const tpl = unw(await callTool('agent_ui_get', { id: TEMPLATE_AGENT_ID }, { timeoutMs: 20000 }))
  const existing = agentRow(AGENT_ID)
  const payload = {
    id: existing?.id,
    name: 'T5c 续跑探针',
    identifier: AGENT_ID,
    description: '断点续跑真机判据用（临时，T5-c），用完可删。',
    scenario: tpl.scenario,
    llmId: tpl.llmId,
    llmConfig: tpl.llmConfig,
    systemPrompt: '你是被外部驱动调用的执行体，只按用户给定的步骤在工作区内写文件，不做额外发挥。',
    isActive: true,
    allowSandbox: false,
    memoryMode: 'off',
    // 计划门禁关掉：本批判据看的是"断点能不能接上"，别让计划卡抢戏。
    planAutoApproveMode: 'never',
    // full_access：不弹审批卡，取消落在步骤边界，判据只压续跑本身。
    runMode: 'full_access',
  }
  if (existing) await callTool('agent_ui_update', { payload }, { timeoutMs: 30000 })
  else await callTool('agent_ui_create', { payload }, { timeoutMs: 30000 })
  const row = agentRow(AGENT_ID)
  if (!row) throw new Error(`临时 Agent 未落库：${AGENT_ID}`)
  if (row.run_mode !== 'full_access') throw new Error(`run_mode 未生效：${row.run_mode}`)
  return row
}

async function status(runId) {
  return unw(await callTool('agent_get_status', { run_id: runId }, { timeoutMs: 20000 }))
}
async function progress(runId) {
  return unw(await callTool('agent_get_run_progress', { run_id: runId }, { timeoutMs: 20000 }))
}
async function trace(runId) {
  return unw(await callTool('agent_get_run_trace', { run_id: runId }, { timeoutMs: 40000 }))
}
async function checkResume(runId) {
  return unw(await callTool('agent_check_resume', { run_id: runId }, { timeoutMs: 30000 }))
}

function fileSig(p) {
  if (!fs.existsSync(p)) return null
  const st = fs.statSync(p)
  return { mtimeMs: st.mtimeMs, size: st.size, text: fs.readFileSync(p, 'utf8').trim() }
}

const OUT = { ts: new Date().toISOString(), rows: [] }
function row(name, expect, got, pass) {
  OUT.rows.push({ name, expect, got, pass })
  console.log(`${pass ? '✅' : '❌'} ${name}\n     期望 ${expect}\n     实到 ${got}`)
}

async function main() {
  fs.mkdirSync(WS, { recursive: true })
  for (const f of Object.values(FILES)) if (fs.existsSync(f)) fs.rmSync(f)
  await initMcp('workduo-t5c-resume')
  const agent = await ensureAgent()
  console.log('[probe] agent =', agent.id, agent.identifier)

  // 会话 + 轮次（带 roundId 才谈得上"轮次按归属收割"这条判据）
  const sess = unw(
    await callTool(
      'agent_session_create',
      { payload: { agentIdentifier: agent.identifier, sessionName: 'T5-c 续跑真机' } },
      { timeoutMs: 30000 },
    ),
  )
  const sessionId = sess?.id || sess?.session?.id
  const rnd = unw(
    await callTool(
      'agent_round_create',
      { payload: { sessionId, roundIndex: 0, userQuestion: TASK_PROMPT, llmCode: agent.llmId } },
      { timeoutMs: 30000 },
    ),
  )
  const roundId = rnd?.id || rnd?.round?.id
  console.log('[probe] session =', sessionId, 'round =', roundId)

  // ── 第一次运行：跑到第 2 步开工后取消 ──
  const started = unw(
    await callTool(
      'agent_run_task',
      { agentId: agent.id, prompt: TASK_PROMPT, workspace: WS, sessionId, roundId },
      { timeoutMs: 30000 },
    ),
  )
  const run1 = started.run_id
  console.log('[probe] run1 =', run1)

  // 等第 1 个文件出现（= 第 1 步真的闭环了），再等第 2 步开工
  const deadline = Date.now() + 420000
  let sawOne = false
  let roundSwept = null
  while (Date.now() < deadline) {
    if (!sawOne && fs.existsSync(FILES.one)) sawOne = true
    if (sawOne) {
      const pr = await progress(run1)
      // 判据⑤的现场：运行**还在跑**（step>=2）时调一次按需收割
      if (!roundSwept && (pr.step ?? 0) >= 2) {
        const sw = unw(await callTool('agent_sweep_orphan_rounds', {}, { timeoutMs: 30000 }))
        const d = db()
        const r = d
          .prepare('SELECT end_time, owner_pid FROM agent_conversation_round WHERE id = ?')
          .get(roundId)
        d.close()
        roundSwept = { swept: sw?.swept, endTime: r?.end_time ?? null, ownerPid: r?.owner_pid ?? null, step: pr.step }
        break
      }
    }
    await sleep(3000)
  }
  await callTool('agent_cancel_task', { agentId: agent.id }, { timeoutMs: 20000 })
  await sleep(9000)
  const st1 = await status(run1)
  saveState({ run1, agentId: agent.id, sessionId, roundId, workspace: WS, roundSwept, st1 })
  console.log('[probe] run1 终态 =', st1.status, st1.endedReason)

  // 图里的步骤实况（判据①的对照基准）
  const nodes = graphNodes(sessionId)
  const doneInGraph = nodes.filter((n) => n.status === 'completed' || n.status === 'skipped')
  const pendingInGraph = nodes.filter((n) => n.status !== 'completed' && n.status !== 'skipped' && n.status !== 'obsolete')

  // 判据⑤
  row(
    '⑤ 运行途中调按需收割，本轮 end_time 不被盖上（owner_pid 判归属）',
    'end_time 为 NULL 且 owner_pid = 本进程 PID',
    `swept=${roundSwept?.swept} end_time=${roundSwept?.endTime} owner_pid=${roundSwept?.ownerPid}（当时 step=${roundSwept?.step}）`,
    !!roundSwept && roundSwept.endTime === null && roundSwept.ownerPid !== null,
  )

  // 判据①（上半）：check 说能续，且步数与图一致
  const c1 = await checkResume(run1)
  row(
    '① 中断的那次能续，且已闭环步数与图一致',
    `resumable=true，doneSteps=${doneInGraph.length}，pending=${pendingInGraph.length}`,
    `resumable=${c1.resumable} blockedBy=${c1.blockedBy ?? '-'} doneSteps=${c1.doneSteps} totalSteps=${c1.totalSteps} pending=[${(c1.pendingTitles || []).join('|')}]`,
    c1.resumable === true && c1.doneSteps === doneInGraph.length && c1.pendingTitles.length === pendingInGraph.length,
  )

  const oneBefore = fileSig(FILES.one)

  // 判据②（前一次答案）
  const c2before = { resumable: c1.resumable, blockedBy: c1.blockedBy ?? null }

  // ── 续跑 ──
  const rs = unw(await callTool('agent_resume', { run_id: run1 }, { timeoutMs: 60000 }))
  const run2 = rs.run_id
  if (!run2) {
    console.log('[probe] 续跑没起来：', JSON.stringify(rs))
    process.exit(1)
  }
  console.log('[probe] run2 =', run2)

  const d0 = db()
  const ledger = d0
    .prepare('SELECT run_id, resumed_from, session_id, owner_pid, status FROM agent_run WHERE run_id = ?')
    .get(run2)
  d0.close()
  row(
    '①b 续跑是新一次运行，台账记 resumed_from 指回旧 run',
    `resumed_from=${run1}`,
    `run_id=${ledger?.run_id} resumed_from=${ledger?.resumed_from} owner_pid=${ledger?.owner_pid} session_id=${ledger?.session_id === sessionId ? '同一会话' : ledger?.session_id}`,
    ledger?.resumed_from === run1 && ledger?.owner_pid !== null,
  )

  // 等新运行跑完
  const d2 = Date.now() + 600000
  let st2 = await status(run2)
  while (Date.now() < d2 && !['succeeded', 'partial', 'failed', 'cancelled', 'blocked'].includes(st2.status)) {
    await sleep(5000)
    st2 = await status(run2)
  }
  console.log('[probe] run2 终态 =', st2.status, st2.endedReason)

  const oneAfter = fileSig(FILES.one)
  const twoAfter = fileSig(FILES.two)
  const threeAfter = fileSig(FILES.three)
  // 🔴 光看 one.txt 的 mtime 不够（第一轮就是这里假绿的）：模型可以自己先 `path_exists`
  // 发现文件在、于是不重写，文件没动但那一步仍然被完整跑过一遍（照样烧 LLM 调用）。
  // 硬证据是**这条运行的逐步骤报文里不该出现第 1 步**——run_subtask 真跑了才会发 transcript。
  const run2Tr = traceInner(await trace(run2))
  const run2Steps = (run2Tr?.events || [])
    .filter((e) => (e.event || e.type) === 'agent-subtask-transcript')
    .map((e) => e.payload?.step)
  row(
    '①c 已闭环的那一步没被重做（新运行的逐步骤报文里不出现它），未完成的步骤被做完',
    'run2 的 transcript 步骤不含 1；one.txt 内容不变；two.txt / three.txt 都存在',
    `run2 跑过的步骤 = [${run2Steps.join(',')}]；one: ${oneBefore ? oneBefore.text : '不存在'} → ${oneAfter ? oneAfter.text : '不存在'}（mtime ${oneBefore?.mtimeMs} → ${oneAfter?.mtimeMs}）；two=${twoAfter ? twoAfter.text : '缺失'} three=${threeAfter ? threeAfter.text : '缺失'}`,
    !!oneBefore && !!oneAfter && oneAfter.text === oneBefore.text && !run2Steps.includes(1) && !!twoAfter && !!threeAfter,
  )

  // 判据②（后一次答案）：同一个 run_id 必须改口
  const c2after = await checkResume(run1)
  row(
    '② 同一个 run_id 撞两次：续过之后再问必须改口 already_resumed',
    '第一次 resumable=true；第二次 blockedBy=already_resumed 且 resumedBy=run2',
    `第一次 ${JSON.stringify(c2before)}；第二次 blockedBy=${c2after.blockedBy} resumedBy=${c2after.resumedBy} resumable=${c2after.resumable}`,
    c2before.resumable === true && c2after.blockedBy === 'already_resumed' && c2after.resumedBy === run2,
  )

  // 判据③：四类不可续的处境给出四个不同的码
  const cNoSession = await checkResume(NO_SESSION_RUN)
  const cNoAgent = await checkResume(NO_AGENT_RUN)
  const cSucceeded = await checkResume(SUCCEEDED_RUN)
  const codes = [c2after.blockedBy, cNoSession.blockedBy, cSucceeded.blockedBy, cNoAgent.blockedBy]
  row(
    '③ 四种续不了的处境给出四个不同的码（不是一个万能原因）',
    'already_resumed / no_session / not_interrupted / no_agent 互不相同',
    `已续过=${codes[0]} 无会话归属=${codes[1]} 跑完的=${codes[2]} 角色已删=${codes[3]}`,
    new Set(codes).size === 4
      && codes[0] === 'already_resumed'
      && codes[1] === 'no_session'
      && codes[2] === 'not_interrupted'
      && codes[3] === 'no_agent',
  )

  // 判据④：逐条报文进了运行档案
  // trace 的返回体是 {trace:{events,...}}：不剥一层会读到 0 条事件
  // （第一版判据④就是这么假红的——库里明明有 3 条 agent-subtask-transcript）
  const tr = traceInner(await trace(run2))
  const evs = tr?.events || []
  const transcripts = evs.filter((e) => (e.event || e.type) === 'agent-subtask-transcript')
  const allMsgs = transcripts.flatMap((e) => e.payload?.messages || [])
  const roles = [...new Set(allMsgs.map((m) => m.role))]
  row(
    '④ 每步逐条消息落进运行档案（含 tool 角色 = 不是那三条合成摘要）',
    '至少 1 条 agent-subtask-transcript，且 messages 里出现 role=tool',
    `事件 ${transcripts.length} 条，报文 ${allMsgs.length} 条，role 集合 = {${roles.join(',')}}`,
    transcripts.length >= 1 && roles.includes('tool'),
  )

  saveState({ run1, run2, agentId: agent.id, sessionId, roundId, workspace: WS, roundSwept, st1, st2, c1, c2after, cNoSession, cNoAgent, cSucceeded, oneBefore, oneAfter, twoAfter, threeAfter, transcripts: transcripts.length, messages: allMsgs.length, roles })
  console.log('\n================ 判据汇总 ================')
  for (const r of OUT.rows) console.log(`${r.pass ? 'PASS' : 'FAIL'} | ${r.name}`)
  const bad = OUT.rows.filter((r) => !r.pass).length
  console.log(`\n${OUT.rows.length - bad}/${OUT.rows.length} 通过`)
  process.exit(bad ? 1 : 0)
}

async function report() {
  const s = loadState()
  const d = db()
  const ledger = d
    .prepare('SELECT run_id, resumed_from, status, ended_reason, owner_pid FROM agent_run WHERE run_id IN (?,?)')
    .all(s.run1, s.run2)
  d.close()
  console.log('run1 =', s.run1, JSON.stringify(s.st1))
  console.log('run2 =', s.run2, JSON.stringify(s.st2))
  console.log('台账 =', JSON.stringify(ledger, null, 1))
  console.log('轮次收割现场 =', JSON.stringify(s.roundSwept))
  console.log('check(已续过) =', JSON.stringify(s.c2after))
  console.log('check(无会话) =', JSON.stringify(s.cNoSession))
  console.log('check(角色已删) =', JSON.stringify(s.cNoAgent))
  console.log('check(跑完的) =', JSON.stringify(s.cSucceeded))
  console.log('one.txt 前后 =', JSON.stringify(s.oneBefore), '→', JSON.stringify(s.oneAfter))
  console.log('two/three =', JSON.stringify(s.twoAfter), JSON.stringify(s.threeAfter))
  console.log('transcript 事件/报文/role =', s.transcripts, s.messages, s.roles)
}

if (process.argv[2] === 'report') await report()
else await main()
