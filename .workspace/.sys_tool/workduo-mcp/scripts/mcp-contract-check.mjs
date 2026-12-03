// MCP 契约校验器（2026-12-03 MCP 对账批次产物）
//
// 存在理由：内建 MCP 的工具描述**就是产品对外契约**——Codex / Claude Code / WorkBuddy 接进来
// 只看得见 description 与 inputSchema，看不见 Rust。描述与真实行为分叉时驱动方会得到不可信
// 结论（实证：agent_get_status 曾把台账 partial/completed_with_skips 报成 done）。
// 本轮对账的最终交付物不是"这次修好的几条描述"，而是**能自己发现漂移的机检**。
//
// 分层：静态检查（①③④⑥⑦）只读源码，不要求 App 在跑；动态检查（②）需要 18755 可达，
// 不可达时跳过并明确声明——跳过不等于通过。
//
// 用法：
//   node mcp-contract-check.mjs              # 全量（18755 不可达自动降级为纯静态）
//   node mcp-contract-check.mjs --static     # 只跑静态（比对基线快照）
//   node mcp-contract-check.mjs --dump       # 刷新 baseline/tools-schema.json
//   node mcp-contract-check.mjs --json       # 机器可读结论（供发布门禁消费）
// 退出码：0 = 无违例；1 = 有违例；2 = 仅 WARN；3 = 环境/前置错误
import fs from 'node:fs'
import net from 'node:net'
import path from 'node:path'
import { initMcp, rawPost, callTool, MCP } from './agent_task_driver.mjs'

const HERE = import.meta.dirname
const SKILL_DIR = path.resolve(HERE, '..')
const REPO_ROOT = path.resolve(SKILL_DIR, '../../..')
const MCP_RS = path.join(REPO_ROOT, 'src-tauri', 'src', 'mcp_server.rs')
const RUN_RS = path.join(REPO_ROOT, 'src-tauri', 'src', 'agent', 'run.rs')
const GATE_RS = path.join(REPO_ROOT, 'src-tauri', 'src', 'agent', 'hitl', 'gate.rs')
const COMMANDS_RS = path.join(REPO_ROOT, 'src-tauri', 'src', 'agent', 'commands.rs')
const BASELINE = path.join(SKILL_DIR, 'baseline', 'tools-schema.json')
const SRC_GLOBS = ['src-tauri/src', 'src/core', 'src/pages', 'src/types']

const VIOLATIONS = []
const WARNS = []
const NOTES = []
let JSON_MODE = false
function viol(check, target, detail, evidence) { VIOLATIONS.push({ check, target, detail, evidence: evidence || [] }) }
function warn(check, target, detail, evidence) { WARNS.push({ check, target, detail, evidence: evidence || [] }) }
function note(msg) { NOTES.push(msg); if (!JSON_MODE) console.log(`  · ${msg}`) }
function rel(p) { return path.relative(REPO_ROOT, p).replace(/\\/g, '/') }
function readSrc(f) { return fs.readFileSync(f, 'utf8') }
function has(f) { return fs.existsSync(f) }
function lineOf(src, off) { let l = 1; for (let i = 0; i < off; i++) if (src[i] === '\n') l++; return l }

// ================================================================ 源码解析
/** 抓 tools_list() 里的 tool("name", desc, json!({...})) 注册块。 */
function parseRegistrations(src) {
  const out = []
  const re = /^[ \t]+tool\(\s*\n?[ \t]*"([a-zA-Z0-9_-]+)"/gm
  let m
  while ((m = re.exec(src))) out.push({ name: m[1], line: lineOf(src, m.index), body: extractBlock(src, m.index) })
  return out
}
/** 从 `tool(` 处做括号配平取整块（跳过字符串内的括号）。 */
function extractBlock(src, start) {
  let i = src.indexOf('(', start)
  if (i < 0) return ''
  let depth = 0, inStr = false, esc = false
  for (; i < src.length; i++) {
    const c = src[i]
    if (inStr) { if (esc) esc = false; else if (c === '\\') esc = true; else if (c === '"') inStr = false; continue }
    if (c === '"') { inStr = true; continue }
    if (c === '(' || c === '{' || c === '[') depth++
    else if (c === ')' || c === '}' || c === ']') { depth--; if (depth === 0) return src.slice(start, i + 1) }
  }
  return src.slice(start, start + 6000)
}
/** 抓 `pub mod NAME { pub const X: &str = "v"; ... }` 的值表。 */
function parseConstMod(src, modName) {
  const i = src.indexOf(`pub mod ${modName} {`)
  if (i < 0) return null
  const body = src.slice(i, src.indexOf('\n}', i) > 0 ? src.indexOf('\n}', i) : i + 3000)
  const out = {}
  const re = /pub const ([A-Z0-9_]+)\s*:\s*&str\s*=\s*"([^"]+)"/g
  let m
  while ((m = re.exec(body))) out[m[1]] = { value: m[2], line: lineOf(src, i + m.index) }
  return out
}
/** 抓 gate.rs 的 RunMode：枚举变体（权威档数）+ parse/as_str 里的字符串。 */
function parseRunModes(src) {
  const out = {}
  const d = src.indexOf('pub enum RunMode')
  if (d >= 0) {
    const body = src.slice(d, (src.indexOf('\n}', d) > 0 ? src.indexOf('\n}', d) : d + 600))
    const vre = /^\s{4}([A-Z][A-Za-z]+),/gm
    let mv
    while ((mv = vre.exec(body))) out['__v_' + mv[1]] = { variant: mv[1], line: lineOf(src, d + mv.index) }
  }
  const a = src.indexOf('pub fn as_str(self)')
  if (a >= 0) {
    const body = src.slice(a, a + 700)
    const re = /RunMode::([A-Za-z]+)\s*=>\s*"([a-z_]+)"/g
    let m
    while ((m = re.exec(body))) out[m[2]] = { variant: m[1], wire: true, line: lineOf(src, a + m.index) }
  }
  return out
}

// ================================================================ ③ 机制名清单
// 每条：term = 契约文本里出现的机制名；probe = 期望在代码里找到的标识符；
// declOnlyOk = 该机制本就只在前端声明（不期望 Rust 消费者）。
// 判"已失效"的机检口径：**剥掉注释行后仍有命中**才算有消费者；
// 只剩 types/mapper/validate 里的声明 = 无行为消费者（WARN），因为描述会把它当成开关教给驱动方。
const MECHANISMS = [
  { term: 'runMode / run_mode（审批判据的唯一开关）', probe: 'run_mode', mustHaveCodeHit: true, expectContractText: true },
  { term: 'gate::decide（模式 × 副作用档位）', probe: 'fn decide(', mustHaveCodeHit: true },
  { term: 'gate::escalate（参数级升档，看现场落在哪）', probe: 'fn escalate(', mustHaveCodeHit: true },
  { term: 'full_access 恒不升档', probe: 'RunMode::FullAccess', mustHaveCodeHit: true },
  { term: 'workspace_auto 档', probe: 'workspace_auto', mustHaveCodeHit: true },
  { term: 'planAutoApproveMode 只剩失败轴', probe: 'plan_auto_approve_mode', mustHaveCodeHit: true },
  { term: 'host_grant 分表（remember 仅 host 域）', probe: 'host_grant', mustHaveCodeHit: true },
  { term: '审批卡超时 300s（单 Agent）', probe: 'SINGLE_AGENT_APPROVAL_TIMEOUT_SECS', mustHaveCodeHit: true },
  { term: '审批卡超时 900s（成员）', probe: 'MEMBER_APPROVAL_TIMEOUT_SECS', mustHaveCodeHit: true },
  { term: '恢复卡超时 900s', probe: 'WAIT_TIMEOUT', mustHaveCodeHit: true , contractTerm: '恢复卡' },
  { term: 'status::partial（终态多一档）', probe: 'PARTIAL', mustHaveCodeHit: true, expectContractText: true , contractTerm: 'partial' },
  { term: 'reason::completed_with_skips', probe: 'COMPLETED_WITH_SKIPS', mustHaveCodeHit: true, expectContractText: true , contractTerm: 'completed_with_skips' },
  { term: 'is_terminal_status（终态判定唯一入口）', probe: 'fn is_terminal_status', mustHaveCodeHit: true },
  { term: 'ledger_status（对外报告用台账态，不用内存三态）', probe: 'ledger_status', mustHaveCodeHit: true },
  { term: 'agent-run-started 事件', probe: 'agent-run-started', mustHaveCodeHit: true },
  { term: 'agent_run_asset_pin（能力快照表）', probe: 'agent_run_asset_pin', mustHaveCodeHit: true },
  { term: 'classify_tier（恢复门禁 A/B 档）', probe: 'fn classify_tier', mustHaveCodeHit: true },
  { term: 'edge_targets / evaluate_edge（受保护路径判据）', probe: 'evaluate_edge', mustHaveCodeHit: true },
  { term: 'RISKY_SIGNALS（受保护信号表，非关键词词表）', probe: 'RISKY_SIGNALS', mustHaveCodeHit: true },
  { term: 'autoToolExecMode（旧布尔开关）', probe: 'auto_tool_exec_mode', mustHaveCodeHit: false, flagDeclOnly: true },
  { term: 'allow_grant_memory（v45 已删的死列，不得复活）', probe: 'allow_grant_memory', mustHaveCodeHit: false, mustBeAbsent: true },
  { term: 'Escalation 只剩 reason（本地"同信号不再问"授权集已撤销）', probe: '__escalation_shape__', mustHaveCodeHit: true },
  { term: 'remember 只对 host: 前缀生效（本地审批无记住机制）', probe: 'key.starts_with("host:")', mustHaveCodeHit: true },
  // ── 2026-12-03 M1 三项收口后新增的对外承诺（漂移要能被机检发现）──
  { term: '步骤终态由 native__submit_step_result 提交（没提交=未完成）', probe: 'UNSUBMITTED_NOTE', mustHaveCodeHit: true, expectContractText: true , contractTerm: 'native__submit_step_result' },
  { term: '提交槽是 per-step 的（并行步骤不得共用）', probe: 'step_submit', mustHaveCodeHit: true },
  { term: '该工具不挂给简单对话路径（无步骤收口方）', probe: 'STEP_PROTOCOL_TOOLS', mustHaveCodeHit: true },
  { term: '取消与跳过分家（Cancelled ≠ Skip）', probe: 'ApprovalOutcome::Cancelled', mustHaveCodeHit: true, expectContractText: true },
  { term: '成员审批只认 approve（未知决策串按拒绝）', probe: 'eq_ignore_ascii_case("approve")', mustHaveCodeHit: true },
  { term: '自动跳过也记降级（never 档不再假报 succeeded）', probe: '已自动跳过，未真正完成', mustHaveCodeHit: true },
  { term: "agent_get_status 回读台账（source='ledger'）", probe: 'fn ledger_status', mustHaveCodeHit: true , contractTerm: 'source=' },
  // ── T5-a（2026-12-04）：挂起可见与提前收尾留材料，两条都是对外承诺过的行为 ──
  { term: 'awaiting_decision（等人点头时台账/状态有挂起档）', probe: 'pub async fn awaiting_decision', mustHaveCodeHit: true, expectContractText: true, contractTerm: 'awaiting_decision' },
  { term: 'orphaned_awaiting（等决策时被杀 ≠ 干活中被杀）', probe: 'ORPHANED_AWAITING', mustHaveCodeHit: true, expectContractText: true, contractTerm: 'orphaned_awaiting' },
  { term: '提前收尾回填轮次（取消的运行不留空转录）', probe: 'async fn persist_aborted_round', mustHaveCodeHit: true, expectContractText: true, contractTerm: 'raw_messages_json' },
  // ── T5-b（2026-12-04）：运行中追加引导，两个入口共用一条实现 ──
  { term: 'enqueue_run_guidance（运行中插话的唯一实现，命令与 MCP 共用了它）', probe: 'pub async fn enqueue_run_guidance(', mustHaveCodeHit: true, expectContractText: true, contractTerm: 'agent_submit_guidance' },
  { term: '插话排队到工具轮边界（不打断当前这一步）', probe: 'EFFECTIVE_AT', mustHaveCodeHit: true, expectContractText: true, contractTerm: 'next_tool_round' },
  { term: 'agent_run_inject（插话审计：queued → delivered | dropped）', probe: 'agent_run_inject', mustHaveCodeHit: true, expectContractText: true, contractTerm: 'agent_run_inject' },
  // ── T5-c（2026-12-04）：断点续跑 + 授权键名实修正。每一条都是"对外说得出才用得上"的承诺 ──
  { term: 'resume_run（单 Agent 跨进程续跑：新 run_id + resumed_from）', probe: 'pub async fn resume_run(', mustHaveCodeHit: true, expectContractText: true, contractTerm: 'agent_resume' },
  { term: 'check_run_resume（能不能续、为什么不能，判据只在后端一处）', probe: 'pub async fn check_run_resume(', mustHaveCodeHit: true, expectContractText: true, contractTerm: 'agent_check_resume' },
  { term: 'resume_source（按 (session, run) 取计划，被作废的不取）', probe: 'pub fn resume_source(', mustHaveCodeHit: true },
  { term: '续跑只读快照，不再调 plan_to_graph 销毁恢复源（P5）', probe: 'resume_never_destroys_its_own_recovery_source', mustHaveCodeHit: true },
  { term: '每步逐条消息进运行档案（P6：agent-subtask-transcript）', probe: 'agent-subtask-transcript', mustHaveCodeHit: true, expectContractText: true, contractTerm: 'agent-subtask-transcript' },
  { term: 'host 授权键不许是空串（跨运行不互认的兜底闸）', probe: 'fn grant_key_usable(', mustHaveCodeHit: true },
  { term: '轮次收割按 owner_pid 判无主（与 agent_run 同一条纪律）', probe: 'WHERE end_time IS NULL AND (owner_pid IS NULL OR owner_pid <> ?)', mustHaveCodeHit: true },
]
const DECL_FILES = /src[\\/]types[\\/]|agent-mapper\.ts|mcpBridge-validate\.ts|src[\\/]core[\\/]mapper/
const isComment = (l) => /^\s*(\/\/|\/\*|\*|#)/.test(l)

function walkFiles(dir, acc) {
  if (!has(dir)) return acc
  for (const e of fs.readdirSync(dir, { withFileTypes: true })) {
    if (e.name === 'node_modules' || e.name === 'target' || e.name === '.git') continue
    const p = path.join(dir, e.name)
    if (e.isDirectory()) walkFiles(p, acc)
    else if (/\.(rs|ts|tsx)$/.test(e.name)) acc.push(p)
  }
  return acc
}
/// 反向取证：这条机制在**契约文本**（tools/list 描述 / SKILL.md）里的原话是什么。
/// 有代码命中却找不到原话 = 能力还在但不再对外承诺（驱动方无从知道）；
/// 有原话但代码没命中 = 描述在骗人。两个方向都要看得见，只查一边就是半套对账。
function contractSnippet(m) {
  // contractTerm：契约文本里应当出现的写法（Rust 常量名 `PARTIAL` 不该拿去比对描述里的 `partial`）。
  const keys = [m.contractTerm, m.probe, m.term.split(/[（(／/]/)[0].trim()].filter(Boolean)
  let tools = []
  try { tools = JSON.parse(readSrc(BASELINE)).tools } catch { tools = [] }
  for (const k of keys) {
    if (k.length < 5) continue
    for (const t of tools) {
      const d = t.description || ''
      const i = d.indexOf(k)
      if (i >= 0) {
        const s = d.slice(Math.max(0, i - 40), i + k.length + 70).replace(/\s+/g, ' ').trim()
        return `${t.name}：…${s}…`
      }
    }
  }
  const skill = has(path.join(SKILL_DIR, 'SKILL.md')) ? readSrc(path.join(SKILL_DIR, 'SKILL.md')) : ''
  for (const k of keys) {
    if (k.length < 5) continue
    const i = skill.indexOf(k)
    if (i >= 0) return `SKILL.md:L${lineOf(skill, i)}：…${skill.slice(i, i + 90).replace(/\s+/g, ' ').trim()}…`
  }
  return null
}
function grepTerm(term) {  const files = []
  for (const g of SRC_GLOBS) walkFiles(path.join(REPO_ROOT, g), files)
  const hits = []
  for (const f of files) {
    const lines = readSrc(f).split(/\r?\n/)
    lines.forEach((l, i) => {
      if (!l.includes(term)) return
      hits.push({ file: rel(f), line: i + 1, text: l.trim(), comment: isComment(l), decl: DECL_FILES.test(f) })
    })
  }
  return hits
}
function checkMechanisms() {
  const files = []
  for (const g of SRC_GLOBS) walkFiles(path.join(REPO_ROOT, g), files)
  const cache = new Map()
  for (const m of MECHANISMS) {
    // 形状断言：撤销授权集后 Escalation 只该有 reason 一个字段，加回 grant_key 就是复活
    if (m.probe === '__escalation_shape__') {
      const g = readSrc(GATE_RS)
      const i = g.indexOf('pub struct Escalation')
      if (i < 0) { viol('mechanism', m.term, 'gate.rs 里找不到 pub struct Escalation'); continue }
      const body = g.slice(i, (g.indexOf('\n}', i) > 0 ? g.indexOf('\n}', i) : i + 600))
      if (body.includes('grant_key')) viol('mechanism', m.term,
        'Escalation 又带上了 grant_key —— 本地"同信号不再问"授权集复活，与 agent_submit_approval 描述矛盾',
        [`${rel(GATE_RS)}:${lineOf(g, i)}`])
      else notes3.push(`✅ ${m.term}：结构只有 reason（${rel(GATE_RS)}:${lineOf(g, i)}）`)
      continue
    }
    if (!cache.has(m.probe)) cache.set(m.probe, grepTerm(m.probe))
    const hits = cache.get(m.probe)
    const code = hits.filter((h) => !h.comment)
    const behavioral = code.filter((h) => !h.decl)
    if (m.mustBeAbsent) {
      if (code.length) viol('mechanism', m.term, `描述性机制已撤销，但代码里仍有 ${code.length} 处非注释命中（疑似复活或残留）`, code.slice(0, 3).map((h) => `${h.file}:${h.line}`))
      else notes3.push(`✅ ${m.term}：代码里已无残留`)
      continue
    }
    if (!code.length) {
      viol('mechanism', m.term, `契约文本承诺的机制在代码里 grep 不到非注释命中（probe="${m.probe}"）`)
      continue
    }
    if (m.flagDeclOnly && !behavioral.length) {
      // 无行为消费者本身不是错——错的是**把它当开关教给驱动方**。
      // 所以契约文本（tools/list 描述）里只要明确说它已失效，就按已收口处理。
      let declaredDead = false
      try {
        const tools = JSON.parse(readSrc(BASELINE)).tools
        const camel = m.probe.replace(/_([a-z])/g, (_, c) => c.toUpperCase())
        declaredDead = tools.some((t) => {
          const d = t.description || ''
          return d.includes(camel) && /(已无消费者|已失效|不再|不产生任何效果|别再传|勿)/.test(d)
        })
      } catch { declaredDead = false }
      if (declaredDead) {
        notes3.push(`✅ ${m.term}：代码无行为消费者，且契约文本已明确告知驱动方别再传（不是假开关）`)
        continue
      }
      warn('mechanism', m.term, `只剩声明/映射命中（${code.length} 处全在 types·mapper·validate），无行为消费者——描述若仍把它当开关教给驱动方即为假`,
        code.slice(0, 3).map((h) => `${h.file}:${h.line}`))
      notes3.push(`⚠️ ${m.term}：无行为消费者（声明残留）`)
      continue
    }
    notes3.push(`✅ ${m.term}：${behavioral.length} 处行为命中（${behavioral[0].file}:${behavioral[0].line}）`)
    const snip = contractSnippet(m)
    if (snip) notes3.push(`   契约原文 ${snip}`)
    // expectContractText：这条是**对外承诺**，契约文本里必须说得出（否则驱动方不知道能用）。
    // 没标的属于引擎内部不变量（如 fn decide 的签名），契约文本没提它是正常的。
    else if (m.expectContractText) warn('mechanism', m.term, `代码里有 ${behavioral.length} 处行为命中，但 tools/list 描述与 SKILL.md 都找不到它的说法——对外承诺缺失，驱动方不知道能用`,
      [`${behavioral[0].file}:${behavioral[0].line}`])
    else notes3.push('   契约原文（未对外承诺：引擎内部不变量）')
  }
  return `③ 机制名回代码：${MECHANISMS.length} 条，违例 ${VIOLATIONS.filter((v) => v.check === 'mechanism').length}，WARN ${WARNS.filter((v) => v.check === 'mechanism').length}`
}
const notes3 = []

// ================================================================ ④ 枚举对账
function checkEnums() {
  const src = readSrc(RUN_RS)
  const st = parseConstMod(src, 'status')
  const rs = parseConstMod(src, 'reason')
  if (!st || !rs) { viol('enum', 'run.rs 常量表', '解析不到 pub mod status / pub mod reason'); return '④ 枚举：❌ 常量表解析失败' }
  const gate = readSrc(GATE_RS)
  const modes = parseRunModes(gate)
  // 描述必须覆盖台账终态，否则驱动方按描述写死判断就会漏档
  const tools = JSON.parse(readSrc(BASELINE)).tools
  const gs = tools.find((t) => t.name === 'agent_get_status')
  if (!gs) { viol('enum', 'agent_get_status', '基线里没有该工具'); return '④ 枚举：❌' }
  const d = gs.description
  const missing = ['succeeded', 'partial', 'blocked', 'failed', 'cancelled'].filter((v) => !d.includes(v))
  if (missing.length) viol('enum', 'agent_get_status 描述', `台账终态取值未出现在描述里：${missing.join(',')}`, [`${rel(RUN_RS)}:status`])
  if (!d.includes('completed_with_skips')) warn('enum', 'agent_get_status 描述', '描述未点名 completed_with_skips')
  // T5-a：`awaiting_decision` 与 `orphaned_awaiting` 都是台账**真的会产生**的取值
  //（前者由 run::awaiting_decision 在四类挂起点写，后者由启动清扫按死前状态细分）。
  // 描述里说不出 = 驱动方不知道有这一档，等于 P1 换了个形式还在：库里有值、外面读不懂。
  const parked = ['awaiting_decision', 'orphaned_awaiting'].filter((v) => !d.includes(v))
  if (parked.length) viol('enum', 'agent_get_status 描述漏挂起词汇',
    `台账会产生这些取值但对外描述没写：${parked.join(',')}（驱动方会把"在等人点头"读成"还在干活"）`,
    [`${rel(RUN_RS)}:status`, `${rel(MCP_RS)}:agent_get_status`])
  else notes4.push('✅ 挂起词汇（awaiting_decision / orphaned_awaiting）已进对外描述')
  // 挂起态的产生方必须仍然在（删掉 run.rs 的 park 写路径 = P1 原样回来，而描述里那句话会变成谎）
  if (!/bind\(status::AWAITING_DECISION\)/.test(src)) viol('enum', 'AWAITING_DECISION 没有产生方',
    '状态常量在、但没人往台账写它（P1 的原始形态）', [`${rel(RUN_RS)}:park_in`])
  // 裸字面量：ended_reason 出现了值但常量表没有 → 词汇表不是唯一源
  const reasonVals = new Set(Object.values(rs).map((x) => x.value))
  const sqlReasons = [...src.matchAll(/ended_reason\s*=\s*'([a-z_]+)'/g)].map((m) => [m[1], lineOf(src, m.index)])
  const bare = sqlReasons.filter(([v]) => !reasonVals.has(v) && v !== '?')
  if (bare.length) warn('enum', 'run.rs ended_reason 裸字面量',
    `这些值出现在 SQL 里但不在 reason:: 常量表 → 词汇表非唯一源，加档时容易漏改：${bare.map(([v, l]) => `${v}(L${l})`).join(' ')}`)
  // 其它观测工具不得再用旧的两词词汇对外报状态
  const offenders = []
  for (const t of tools) {
    if (!/^agent_(get_run_progress|wait_task|get_status)$/.test(t.name)) continue
    const dd = t.description || ''
    const loose = /\bstatus\((?!.*succeeded)/.test(dd) || /终态（done\/error）/.test(dd) || /status\(done\/error/.test(dd)
    if (loose) offenders.push(t.name)
  }
  if (offenders.length) viol('enum', '状态词汇仍分裂',
    `这些对外观测工具的描述仍只写 done/error，不看台账词汇表（succeeded|partial|blocked|failed|cancelled）：${offenders.join(',')}`,
    [`${rel(MCP_RS)}:tools_list`, `${rel(REPO_ROOT + '/src-tauri/src/agent/engine/runtime.rs')}:RunRecord.status`])
  // 观测族数据源：run 不在内存注册表时必须有台账回读（`ledger_status`），
  // 且描述要声明回读后的射程（`pending` 恒 null）——否则驱动方会把"查不到挂起"
  // 读成"没有挂起"，或把有台账的运行当不存在。
  const cmd = readSrc(COMMANDS_RS)
  const bi = cmd.indexOf('async fn build_status_detail')
  if (bi >= 0) {
    const body = cmd.slice(bi, bi + 1600)
    const hasFallback = /return ledger_status\(/.test(body) && /fn ledger_status/.test(cmd) && /FROM agent_run/.test(cmd)
    if (!hasFallback) {
      const gap = tools.filter((t) => ['agent_get_status', 'agent_wait_task', 'agent_wait_for_state'].includes(t.name)
        && !/重启|内存|历史 run|台账回退|进程/.test(t.description || ''))
      if (gap.length) viol('enum', '观测族只读内存台账未声明',
        `build_status_detail 不回读 agent_run 表，App 重启后这些工具对历史 run 报"run_id 不存在"，且描述没写这条射程：${gap.map((g) => g.name).join(',')}`,
        [`${rel(COMMANDS_RS)}:${lineOf(cmd, bi)}`])
      else notes4.push('✅ 观测族内存台账射程已在描述里声明')
    } else {
      const gap = tools.filter((t) => ['agent_get_status', 'agent_wait_task', 'agent_wait_for_state'].includes(t.name)
        && !/source/.test(t.description || ''))
      if (gap.length) viol('enum', '台账回读未声明射程',
        `已回读 agent_run（source='ledger'），但这些工具的描述没说明回读后 pending 不可用：${gap.map((g) => g.name).join(',')}`,
        [`${rel(COMMANDS_RS)}:ledger_status`])
      else notes4.push("✅ 观测族已回读台账，并在描述里声明 source='ledger' 的射程")
    }
  }
  // run_mode 档位可达性：① 装配入口 agent_ui_create 的描述必须列出 runMode 字段
  //（mapper 认这个键、validator 不拦未声明字段，能力是有的，缺的是告知）；
  // ② 四档字符串要在 SKILL.md 里说得出，否则驱动方不知道该填哪个。
  const modeVals = Object.keys(modes).filter((k) => /^[a-z_]+$/.test(k))
  const skill = has(path.join(SKILL_DIR, 'SKILL.md')) ? readSrc(path.join(SKILL_DIR, 'SKILL.md')) : ''
  const uiCreate = tools.find((t) => t.name === 'agent_ui_create')
  if (uiCreate && !/runMode/.test(uiCreate.description || '')) {
    viol('enum', 'agent_ui_create 描述漏 runMode',
      `决定要不要弹卡的字段是 run_mode（gate.rs 四档），mapper 认 input.runMode，但装配描述只教了已失效的 planAutoApproveMode/autoToolExecMode——照描述装的无人值守 Agent 仍落 controlled`,
      [`${rel(MCP_RS)}:${uiCreate.name}`, `${rel(REPO_ROOT + '/src/core/mapper/agent-mapper.ts')}:upsertAgent`, `${rel(GATE_RS)}:RunMode`])
  }
  const undocumented = modeVals.filter((v) => !skill.includes(v))
  if (undocumented.length) warn('enum', 'run_mode 档位文档缺口',
    `这些模式在 SKILL.md 里没提过：${undocumented.join(',')}`, [`${rel(GATE_RS)}:as_str`])
  notes4.push(`台账 status 常量 ${Object.keys(st).length} 个：${Object.values(st).map((x) => x.value).join('|')}`)
  notes4.push(`ended_reason 常量 ${reasonVals.size} 个：${[...reasonVals].join('|')}`)
  // T5-c：「这次中断为什么续不了」的原因码也是一张**对外词表**。加档而工具描述/SKILL.md
  // 说不出，驱动方拿到没听过的 blockedBy 就只能猜——与 ended_reason 漏档同一类病。
  {
    const cmdAll = readSrc(COMMANDS_RS)
    const blk = /pub mod resume_block \{([\s\S]*?)\n\}/.exec(cmdAll)
    const blkBody = blk ? blk[1] : ''
    const blkVals = [...blkBody.matchAll(/pub const [A-Z_]+: &str = "([a-z_]+)"/g)].map((m) => m[1])
    const blkHay = JSON.stringify(tools) + skill
    const blkGaps = blkVals.filter((v) => !blkHay.includes("'" + v + "'") && !blkHay.includes(v))
    if (!blkVals.length) {
      viol('enum', 'resume_block 词表', '没能从 commands.rs 解析出续跑原因码（结构被改，本项机检已失效）',
        [`${rel(COMMANDS_RS)}:pub mod resume_block`])
    } else if (blkGaps.length) {
      viol('enum', 'resume_block 原因码未对外说明',
        `这些「续不了」的原因码在工具描述与 SKILL.md 里都找不到：${blkGaps.join(',')}`,
        [`${rel(COMMANDS_RS)}:pub mod resume_block`])
    }
    // 前端那份标签表必须全覆盖（漏一条 = 界面显示裸码，与终态原因是同一条判据）
    const meta = readSrc(path.join(REPO_ROOT, 'src/pages/agent-studio/runs-meta.ts'))
    const unlabeled = blkVals.filter((v) => !new RegExp(`\\b${v}:\\s*'`).test(meta))
    if (unlabeled.length) {
      viol('enum', 'runs-meta 漏配续跑原因标签',
        `这些原因码前端没有中文标签（会显示成裸码）：${unlabeled.join(',')}`,
        [`${rel(path.join(REPO_ROOT, 'src/pages/agent-studio/runs-meta.ts'))}:RESUME_BLOCK_LABELS`])
    }
    notes4.push(`resume_block 原因码 ${blkVals.length} 个：${blkVals.join('|')}`)
  }
  notes4.push(`run_mode ${modeVals.length} 档：${modeVals.join('|')}`)
  return `④ 枚举：台账 ${Object.keys(st).length} 态 / reason ${reasonVals.size} 因 / run_mode ${modeVals.length} 档；违例 ${VIOLATIONS.filter((v) => v.check === 'enum').length}，WARN ${WARNS.filter((v) => v.check === 'enum').length}`
}
const notes4 = []

// ================================================================ ⑥ 描述文本卫生
function checkDescHygiene() {
  const BS = String.fromCharCode(92)
  const bad = []
  const tools = JSON.parse(readSrc(BASELINE)).tools
  for (const t of tools) {
    const d = t.description || ''
    // Rust 续行符写错成 \\n → 契约文本里留下字面 "\n"，驱动方看到的是转义串不是换行
    if (d.includes(BS + 'n') || d.includes(BS + BS)) bad.push([t.name, '含字面转义残留（源码应为 \\n\\ 续行，实际写成 \\\\n）'])
    if (!d.trim()) bad.push([t.name, '描述为空'])
    if (d.length < 20) bad.push([t.name, `描述过短（${d.length} 字），驱动方无从判断语义`])
  }
  for (const [n, why] of bad) warn('hygiene', n, why, [`${rel(MCP_RS)}:${n}`])
  return `⑥ 描述卫生：${tools.length} 条，WARN ${bad.length}`
}

// ================================================================ ⑦ 描述自称的形状/唯一性回查
function checkShapeClaims() {
  const tools = JSON.parse(readSrc(BASELINE)).tools
  const names = new Set(tools.map((t) => t.name))
  for (const t of tools) {
    const d = t.description || ''
    // 「本模块唯一的 X 入口」这类排他断言：只要还有别的工具能做同一件事就是假
    if (/唯一的枚举入口|唯一入口|没有列表工具/.test(d)) {
      const mod = t.name.split('_')[0]
      const peers = [...names].filter((n) => n !== t.name && (n.startsWith(mod + '_list') || n.startsWith('agent_list_')))
      if (peers.length) warn('claim', t.name, `描述自称"唯一枚举入口"，但同类枚举工具仍在：${peers.slice(0, 4).join(',')}`, [`${rel(MCP_RS)}:${t.name}`])
    }
    // 描述里写死的工具数量（如"9 个工具中没有列表工具"）
    const cnt = d.match(/(\d+)\s*个工具/g)
    if (cnt) for (const c of cnt) warn('claim', t.name, `描述写死了工具数量「${c}」，加/删工具后必然失真——改成不带计数的说法`, [`${rel(MCP_RS)}:${t.name}`])
  }
  return `⑦ 描述自称断言回查：WARN ${WARNS.filter((v) => v.check === 'claim').length}`
}

// ================================================================ ⑤ 写路径清单与安全边界
// 驱动方最需要知道的不是"有哪些工具"，而是"哪一下会改数据、改了能不能回退"。
// 本检查把 MCP 工具面按副作用分类，并断言破坏性工具的描述交代了代价。
const DESTRUCTIVE = /(delete|remove|rollback|rebuild|import_file|sweep|cancel|delete_path)/
// `submit_` 补进来（T5-b 时发现）：agent_submit_approval / _plan_decision / _recovery_decision /
// _guidance 四条都会改运行状态，却因名字里没有写类动词被归进"只读"桶——
// 写路径清单少报四类工具，等于给驱动方一张假的副作用地图。
const MUTATING = /(save|create|update|upsert|write|add_|_add|import|rename|bind|anchor|set_|_set|publish|install|compact|submit_)/
function classifyTool(name) {
  if (DESTRUCTIVE.test(name)) return 'destructive'
  if (MUTATING.test(name)) return 'mutating'
  return 'read'
}
function checkWriteSurface(tools) {
  const buckets = { destructive: [], mutating: [], read: [] }
  for (const t of tools) buckets[classifyTool(t.name)].push(t)
  const silent = []
  for (const t of buckets.destructive) {
    const d = t.description || ''
    if (!/不可逆|不可回退|会删除|会同步删除|将覆盖|覆盖|先备份|风险|代价|红线|删除后|确认后|无法还原|不撤销|不可中断|加回来|再写回/.test(d)) silent.push(t.name)
  }
  if (silent.length) warn('write', '破坏性工具未交代代价',
    `这些工具会删/覆盖数据，但描述没写不可逆性或补救路径（驱动方无法评估代价）：${silent.join(',')}`,
    silent.map((n) => `${rel(MCP_RS)}:${n}`))
  // 安全边界的代码事实：MCP 只有"身份闸门"（Bearer 配对 / 本机回环信任 / 浏览器 Origin 拒），
  // 过了闸门就能调**任意**工具——没有 per-tool 权限档位。这条必须写在 SKILL.md 里。
  const authz = readSrc(MCP_RS)
  const perToolScope = /Access::(Device|LocalTrust)[\s\S]{0,400}?(tool_allow|scope|allowlist)/.test(authz)
  const skill = has(path.join(SKILL_DIR, 'SKILL.md')) ? readSrc(path.join(SKILL_DIR, 'SKILL.md')) : ''
  if (!perToolScope && !/无 per-tool|不区分工具|过闸门即可|闸门.*任意工具|没有按工具的权限/.test(skill)) {
    warn('write', 'MCP 安全边界未文档化',
      '鉴权只有身份闸门（配对设备 / 本机回环信任 / 浏览器 Origin 拒），过闸即可调任意工具；SKILL.md 未声明这条，驱动方会以为写路径另有权限档')
  } else notes5.push('✅ 安全边界已声明：闸门只判身份，不区分工具（写路径无 per-tool 权限档）')
  notes5.push(`写路径清单：destructive ${buckets.destructive.length} / mutating ${buckets.mutating.length} / read ${buckets.read.length}（共 ${tools.length}）`)
  for (const n of ['destructive', 'mutating']) {
    const list = buckets[n].map((t) => t.name)
    for (let i = 0; i < list.length; i += 8) notes5.push(`  ${n}: ${list.slice(i, i + 8).join(', ')}`)
  }
  return `⑤ 写路径：破坏性 ${buckets.destructive.length} / 变更 ${buckets.mutating.length} / 只读 ${buckets.read.length}；违例 ${VIOLATIONS.filter((v) => v.check === 'write').length}，WARN ${WARNS.filter((v) => v.check === 'write').length}`
}
const notes5 = []

// ================================================================ ① 数量与名称
function checkCount(tools, regs) {
  if (tools.length !== regs.length) {
    viol('count', 'tools/list vs mcp_server.rs', `live ${tools.length} != 源码注册 ${regs.length}`, [`${rel(MCP_RS)}:tools_list`])
    return `① 工具数：❌ live ${tools.length} != 注册 ${regs.length}`
  }
  const names = new Set(regs.map((r) => r.name))
  if (names.size !== regs.length) viol('count', 'mcp_server.rs 重名', `注册 ${regs.length} 个但唯一名 ${names.size} 个`)
  const liveNames = new Set(tools.map((t) => t.name))
  const onlySrc = [...names].filter((n) => !liveNames.has(n))
  const onlyLive = tools.map((t) => t.name).filter((n) => !names.has(n))
  if (onlySrc.length || onlyLive.length) viol('count', '工具名集合', `仅源码=${onlySrc.join(',') || '-'} / 仅 live=${onlyLive.join(',') || '-'}`)
  // SKILL.md 写死的工具数必须等于实数：写死数字是这类文档最常见的腐烂点（本轮对账时
  // 正文写 98、分层加总 97、清单标题写 84，三处互相矛盾）。
  const skillPath = path.join(SKILL_DIR, 'SKILL.md')
  if (has(skillPath)) {
    const skill = readSrc(skillPath)
    const claims = [...skill.matchAll(/(?:共 \*\*|返回含 |tools\/list` 返回 )(\d+) 个/g)].map((m) => [m[1], lineOf(skill, m.index)])
    const wrong = claims.filter(([n]) => Number(n) !== tools.length)
    if (wrong.length) viol('count', 'SKILL.md 工具数写死值',
      `正文声明的数量与 tools/list 实数不符：${wrong.map(([n, l]) => `${n}(L${l})`).join(' ')}，实数 ${tools.length}`,
      ['SKILL.md'])
    else if (claims.length) notes1.push(`✅ SKILL.md 写死的工具数 ${claims.length} 处均等于实数 ${tools.length}`)
    else warn('count', 'SKILL.md 工具数', '正文找不到可机检的数量声明（"共 **N** 个"这类），检查是否被改写')
    // 前缀分布也钉住：文档第 612 行那串"agent 37 / kb 15 / …"是加/删工具时最先腐烂的一处
    //（本轮实测就已落后一个：加 agent_submit_guidance 之前它写 37、实际 38）。
    const distLine = /前缀分布 ([^\n（]+)/.exec(skill)
    if (distLine) {
      const claimed = {}
      for (const m of distLine[1].matchAll(/([a-z_]+)\s+(\d+)/g)) claimed[m[1]] = Number(m[2])
      const actual = {}
      for (const t of tools) {
        const p = t.name.split('_')[0]
        actual[p] = (actual[p] || 0) + 1
      }
      const keys = new Set([...Object.keys(claimed), ...Object.keys(actual)])
      const bad = [...keys].filter((k) => (claimed[k] ?? 0) !== (actual[k] ?? 0))
      if (bad.length) viol('count', 'SKILL.md 前缀分布写死值',
        `这些前缀的数量与 tools/list 实数不符：${bad.map((k) => `${k} 声明 ${claimed[k] ?? '-'} / 实到 ${actual[k] ?? '-'}`).join('，')}（合计实数 ${tools.length}）`,
        ['SKILL.md'])
      else notes1.push(`✅ SKILL.md 前缀分布等于实数（${Object.entries(actual).map(([k, v]) => `${k} ${v}`).join(' / ')}）`)
    } else warn('count', 'SKILL.md 前缀分布', '找不到"前缀分布 …"那行，机检无处可比')
  }
  return `① 工具数：✅ live ${tools.length} == 注册 ${regs.length}${names.size === regs.length ? '（名称集合吻合）' : ''}`
}
const notes1 = []

// ================================================================ ② 只读工具最小入参
// bootstrap 解析真实 id，保证「最小合法入参」名副其实；解析不到就退回该工具的宽容路径并记 WARN。
const READ_ONLY = [
  { t: 'agent_project_list', a: () => ({}) },
  { t: 'agent_list_scenarios', a: () => ({}) },
  { t: 'agent_list_models', a: () => ({}) },
  { t: 'agent_list_skills', a: () => ({}) },
  { t: 'agent_list_kbs', a: () => ({}) },
  { t: 'agent_list_mcps', a: () => ({}) },
  { t: 'agent_list_plugins', a: () => ({}) },
  { t: 'agent_list_mcp_tools', a: (c) => ({ mcpId: c.mcpId }) },
  { t: 'agent_ui_list', a: () => ({}) },
  { t: 'agent_ui_get', a: (c) => ({ id: c.uiId }) },
  { t: 'agent_session_list', a: (c) => ({ agentIdentifier: c.agentIdentifier }) },
  { t: 'agent_session_get', a: (c) => ({ id: c.sessionId }) },
  { t: 'agent_round_list', a: (c) => ({ sessionId: c.sessionId }) },
  { t: 'agent_snapshot_list', a: (c) => ({ agentId: c.agentId }) },
  { t: 'agent_session_compact_status', a: (c) => ({ sessionId: c.sessionId }) },
  { t: 'agent_get_run_history', a: (c) => ({ agent_id: c.agentId, limit: 2 }) },
  { t: 'agent_get_run_trace', a: (c) => ({ run_id: c.runId }) },
  { t: 'agent_get_run_logs', a: () => ({ limit: 2 }) },
  { t: 'agent_get_run_progress', a: (c) => ({ run_id: c.runId }) },
  { t: 'kb_list', a: () => ({}) },
  { t: 'kb_get', a: (c) => ({ id: c.kbId }) },
  { t: 'kb_list_assets', a: (c) => ({ kbId: c.kbId }) },
  { t: 'kb_get_tags', a: (c) => ({ kbId: c.kbId, assetId: c.assetId }) },
  { t: 'plugin_list', a: () => ({}) },
  { t: 'plugin_get', a: (c) => ({ id: c.pluginId }) },
  { t: 'plugin_list_run_logs', a: (c) => ({ pluginId: c.pluginId }) },
  { t: 'server_host_list', a: () => ({}) },
  { t: 'server_host_get', a: (c) => ({ id: c.hostId }) },
  { t: 'memory_list', a: () => ({}) },
  { t: 'memory_recall', a: (c) => ({ id: c.memId }) },
  { t: 'memory_heatmap', a: () => ({}) },
  { t: 'memory_list_candidates', a: () => ({}) },
  { t: 'skill_list', a: () => ({}) },
  { t: 'skill_get', a: (c) => ({ id: c.skillId }) },
  { t: 'skill_list_files', a: (c) => ({ identifier: c.skillIdent }) },
  { t: 'skill_read_file', a: (c) => ({ identifier: c.skillIdent, relPath: 'SKILL.md' }) },
  { t: 'squad_list', a: () => ({}) },
  { t: 'squad_get', a: (c) => ({ squadId: c.squadId }) },
  { t: 'squad_get_session', a: (c) => ({ squadId: c.squadId }) },
  { t: 'squad_list_rounds', a: (c) => ({ squadId: c.squadId }) },
]
function envelopeOf(r) {
  if (Array.isArray(r)) return 'array'
  const k = Object.keys(r || {}).sort().join(',')
  if (k === 'data,ok') return '{data,ok}'
  if (k === 'count,rows') return '{count,rows}'
  if (k === 'count,items') return '{count,items}'
  if (k === 'ok') return '{ok}'
  if (k.includes('error')) return '{error}'
  return `{${k}}`
}
async function bootstrap() {
  const c = {}
  const rows = async (t, a) => { try { const r = await callTool(t, a, { timeoutMs: 20000 }); return Array.isArray(r) ? r : (r?.rows || r?.data?.rows || r?.data || r?.items || []) } catch { return [] } }
  const u = async (t, a) => { try { const r = await callTool(t, a, { timeoutMs: 20000 }); return r?.data ?? r } catch { return null } }
  const kb = await rows('kb_list', {}); c.kbId = kb[0]?.id
  const assets = await rows('kb_list_assets', { kbId: c.kbId }); c.assetId = assets[0]?.id
  const pl = await rows('plugin_list', {}); c.pluginId = pl[0]?.id
  const ho = await rows('server_host_list', {}); c.hostId = ho[0]?.id
  const me = await rows('memory_list', {}); c.memId = me[0]?.id
  const sk = await rows('skill_list', {}); c.skillId = sk[0]?.id; c.skillIdent = sk[0]?.identifier
  const sq = await rows('squad_list', {}); c.squadId = sq[0]?.id
  const mc = await rows('agent_list_mcps', {}); c.mcpId = mc[0]?.id
  const ui = await rows('agent_ui_list', {})
  // 优先用契约对账专用探针 Agent（zz-m1-gate-probe）：bootstrap 要建临时会话，
  // 挂在探针名下才不会往用户的 Agent 上留垃圾会话。探针不在位时退回列表首个并说明。
  const probe = ui.find((x) => x.identifier === 'zz-m1-gate-probe') || ui[0]
  c.uiId = probe?.id; c.agentIdentifier = probe?.identifier
  if (!ui.some((x) => x.identifier === 'zz-m1-gate-probe')) c.noProbeAgent = true
  const se = await rows('agent_session_list', { agentIdentifier: c.agentIdentifier }); c.sessionId = se[0]?.id
  if (!c.sessionId && c.agentIdentifier) {
    const created = await u('agent_session_create', { payload: { agentIdentifier: c.agentIdentifier, sessionName: 'MCP契约对账·临时会话' } })
    c.sessionId = created?.id || created?.sessionId
    if (c.sessionId) c.sessionCreated = true
  }
  // agentId 要从带归属信息的行取：memory_list / squad_get 都存了真实 agent id，
  // 而 agent_ui_list 的精简字段里没有（这点本身就该在描述里说明）。
  c.agentId = me[0]?.agentId || se[0]?.agentId || c.uiId
  if (!c.agentId && c.squadId) {
    const sq = await callTool('squad_get', { squadId: c.squadId }, { timeoutMs: 20000 }).catch(() => null)
    c.agentId = sq?.squad?.leader_agent_id || sq?.members?.[0]?.agent_id
  }
  const hist = await u('agent_get_run_history', { agent_id: c.agentId, limit: 1 })
  c.runId = (hist?.items || hist?.data?.items || [])[0]?.run_id
  return c
}
async function checkReadOnly() {
  const ctx = await bootstrap()
  const missing = ['kbId', 'pluginId', 'hostId', 'memId', 'skillId', 'squadId', 'sessionId', 'runId'].filter((k) => !ctx[k])
  if (missing.length) warn('readonly', 'bootstrap', `真实 id 解析不全（${missing.join(',')}），相关工具只能用宽松入参探边界，不构成通过`)
  const out = []
  for (const spec of READ_ONLY) {
    const args = spec.a(ctx)
    if (Object.values(args).some((v) => v === undefined)) { out.push([spec.t, 'SKIP', '缺真实 id']); continue }
    const t0 = Date.now()
    let env, err = null, ok = true
    try { const r = await callTool(spec.t, args, { timeoutMs: 25000 }); env = envelopeOf(r); ok = !(r && typeof r === 'object' && r.ok === false) }
    catch (e) { err = e.message; ok = false; env = 'THROW' }
    const ms = Date.now() - t0
    out.push([spec.t, ms > 15000 ? 'HANG?' : ok ? 'ok' : 'err', `${env} ${ms}ms ` + (err ? err.slice(0, 90) : '')])
  }
  const bad = out.filter(([, s]) => s !== 'ok' && s !== 'SKIP')
  for (const [t, s, d] of bad) if (s === 'HANG?') viol('readonly', t, '最小合法入参下超过 15s 未返回', [`${rel(MCP_RS)}:${t}`])
  // 存在性自相矛盾：同一个 run_id，归档索引说"有"，状态查询说"不存在"。
  // 纯经 MCP 就能抓到，不需要读库——这是观测族只读内存 run_registry 的后果。
  if (ctx.runId) {
    const hist = await callTool('agent_get_run_history', { agent_id: ctx.agentId, limit: 1 }, { timeoutMs: 20000 }).catch(() => null)
    const seen = (hist?.items || []).some((x) => x.run_id === ctx.runId)
    let statusErr = null
    try { await callTool('agent_get_status', { run_id: ctx.runId }, { timeoutMs: 20000 }) } catch (e) { statusErr = e.message }
    if (seen && statusErr) viol('readonly', 'run 存在性自相矛盾',
      `agent_get_run_history 能列出 run ${ctx.runId}，agent_get_status 却说"不存在"（${statusErr.slice(0, 40)}）——历史 run 拿不到状态，外部驱动只能靠猜`,
      [`${rel(COMMANDS_RS)}:${'build_status_detail'}`])
    else if (seen && !statusErr) notes2.push(`✅ 历史 run ${ctx.runId} 可查状态`)
  }
  // 形状漂移检测：响应外层信封（`{data,ok}` / `{count,rows}` / `{count,items}` / 裸数组 …）
  // 是驱动方解包依据，但 tools/list 里没有任何一个工具描述过它。形状变了就是契约变了，
  // 而调用方只会在运行时发现 undefined——所以把它锁成基线，改动必须显式承认。
  const shapeOf = (d) => String(d || '').split('}')[0].split(' ')[0] + '}'
  const prevPath = path.join(SKILL_DIR, 'baseline', 'readonly-shapes.json')
  if (has(prevPath)) {
    try {
      const prev = JSON.parse(readSrc(prevPath)).rows
      const prevMap = new Map(prev.map((r) => [r.tool, shapeOf(r.detail)]))
      const drift = []
      for (const [t, s, d] of out) {
        if (s === 'SKIP') continue
        const p = prevMap.get(t)
        if (p && p !== shapeOf(d)) drift.push(`${t}: ${p} → ${shapeOf(d)}`)
      }
      if (drift.length) viol('shape', '只读工具响应信封变了',
        `驱动方按旧形状解包会拿到 undefined，且没有一处契约文本写过这件事：${drift.join(' / ')}`,
        [`${rel(MCP_RS)}:tools_list`, 'baseline/readonly-shapes.json'])
      else notes2.push(`✅ 响应信封与基线一致（${prevMap.size} 个工具无漂移）`)
    } catch (e) { warn('shape', '基线不可读', `跳过信封漂移检测：${e.message.slice(0, 60)}`) }
  } else warn('shape', '无信封基线', '首次跑：本次结果将成为漂移基线')
  fs.writeFileSync(path.join(SKILL_DIR, 'baseline', 'readonly-shapes.json'),
    JSON.stringify({ generated_at: new Date().toISOString(), ctx: { agentId: ctx.agentId, runId: ctx.runId }, rows: out.map(([t, s, d]) => ({ tool: t, state: s, detail: d })) }, null, 2) + '\n', 'utf8')
  return `② 只读工具最小入参：${out.length} 个，非 ok ${bad.length}，SKIP ${out.filter((x) => x[1] === 'SKIP').length}；信封漂移违例 ${VIOLATIONS.filter((v) => v.check === 'shape').length}（明细见 baseline/readonly-shapes.json）`
}
const notes2 = []

// ================================================================ dump / main
async function fetchToolsList() {
  await initMcp('mcp-contract-check')
  const resp = await rawPost({ jsonrpc: '2.0', id: 9001, method: 'tools/list', params: {} })
  const tools = resp?.result?.tools
  if (!Array.isArray(tools)) throw new Error('tools/list 未返回数组: ' + JSON.stringify(resp).slice(0, 200))
  return tools
}
async function dump() {
  const tools = await fetchToolsList()
  const regs = parseRegistrations(readSrc(MCP_RS))
  fs.mkdirSync(path.dirname(BASELINE), { recursive: true })
  fs.writeFileSync(BASELINE, JSON.stringify({
    _meta: { generated_at: new Date().toISOString(), tool_count: tools.length, registered_count_in_source: regs.length, source_file: rel(MCP_RS) },
    tools: tools.map((t) => ({ name: t.name, description: t.description, inputSchema: t.inputSchema })).sort((a, b) => a.name.localeCompare(b.name)),
  }, null, 2) + '\n', 'utf8')
  console.log(`[dump] ${tools.length} 工具 → ${rel(BASELINE)}（源码注册 ${regs.length}）`)
}
function reachable() {
  return new Promise((res) => {
    const s = net.connect({ host: MCP.host, port: MCP.port, timeout: 1500 })
    const done = (v) => { s.destroy(); res(v) }
    s.on('connect', () => done(true)); s.on('timeout', () => done(false)); s.on('error', () => done(false))
  })
}

async function main() {
  JSON_MODE = process.argv.includes('--json')
  const staticOnly = process.argv.includes('--static')
  if (process.argv.includes('--dump')) { try { await dump() } catch (e) { console.error('[err] dump: ' + e.message); process.exit(3) }; return }
  if (!has(MCP_RS) || !has(RUN_RS) || !has(GATE_RS)) { console.error('[err] 源码路径不对，检查 REPO_ROOT'); process.exit(3) }
  const regs = parseRegistrations(readSrc(MCP_RS))

  let tools = null, live = false
  if (!staticOnly && await reachable()) {
    try { tools = await fetchToolsList(); live = true } catch (e) { note(`tools/list 失败：${e.message}`) }
  } else if (!staticOnly) {
    note('18755 不可达 → ①② 用基线快照代跑（未做实时验证，不是通过）；建议先起 App 再跑一次')
  }
  if (!tools && has(BASELINE)) tools = JSON.parse(readSrc(BASELINE)).tools
  else if (!tools && !has(BASELINE)) { console.error('[err] 无 tools-schema.json，先跑 --dump'); process.exit(3) }

  const results = [checkCount(tools, regs)]
  if (!live && tools.length) note('① 比对用的是基线快照（跑一次 --dump 刷新）')
  results.push(checkMechanisms())
  results.push(checkEnums())
  results.push(checkDescHygiene())
  results.push(checkShapeClaims())
  results.push(checkWriteSurface(tools))
  if (live) results.push(await checkReadOnly())
  else results.push('② 只读工具最小入参：⏭️ 未跑（18755 不可达）——本轮未验证')

  if (JSON_MODE) {
    console.log(JSON.stringify({ ok: !VIOLATIONS.length, live, summary: results, notes: [...NOTES, ...notes1, ...notes3, ...notes4, ...notes2, ...notes5], warnings: WARNS, violations: VIOLATIONS }, null, 2))
  } else {
    console.log('')
    for (const r of results) console.log(r)
    if (notes1.length) { console.log('\n[① 数量明细]'); notes1.forEach((x) => console.log('  ' + x)) }
    if (notes5.length) { console.log('\n[⑤ 写路径明细]'); notes5.forEach((x) => console.log('  ' + x)) }
    if (notes3.length) { console.log('\n[③ 机制名明细]'); notes3.forEach((x) => console.log('  ' + x)) }
    if (notes4.length) { console.log('\n[④ 枚举明细]'); notes4.forEach((x) => console.log('  ' + x)) }
    if (notes2.length) { console.log('\n[② 只读探测明细]'); notes2.forEach((x) => console.log('  ' + x)) }
    if (NOTES.length) { console.log(''); NOTES.forEach((x) => console.log(`  · ${x}`)) }
    if (WARNS.length) { console.log(`\n⚠️ WARN ${WARNS.length} 条:`); for (const w of WARNS) console.log(`  [${w.check}] ${w.target}：${w.detail}` + (w.evidence.length ? `  <- ${w.evidence.join(' ')}` : '')) }
    if (VIOLATIONS.length) { console.log(`\n❌ 违例 ${VIOLATIONS.length} 条:`); for (const v of VIOLATIONS) console.log(`  [${v.check}] ${v.target}：${v.detail}` + (v.evidence.length ? `  <- ${v.evidence.join(' ')}` : '')) }
    else if (!WARNS.length) console.log('\n✅ 全部检查项无违例、无 WARN')
  }
  process.exit(VIOLATIONS.length ? 1 : WARNS.length ? 2 : 0)
}
main().catch((e) => { console.error('FAIL: ' + e.stack); process.exit(3) })
