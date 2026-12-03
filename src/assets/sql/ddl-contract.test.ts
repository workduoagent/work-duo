// @vitest-environment node
// DDL 契约测试需要真实 SQLite 执行；默认 happy-dom 环境会把node:sqlite 当浏览器
// 内建模块尝试打包而报错，故本文件显式切到 node 环境。
import { describe, expect, it } from 'vitest'
import { readFileSync, readdirSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

// ESM 下无 __dirname，由本文件 URL 反推目录
const HERE = dirname(fileURLToPath(import.meta.url))
import { DatabaseSync } from 'node:sqlite'

/**
 * F019/F020 回归：DDL 单一事实源契约。
 *
 * F019：`segments_json` / `last_scheduled_at` 两列原先只存在于 updater.sql，
 * 新库建表即缺列，须靠ALTER 补齐——破坏「init.sql 为 DDL 单一事实源」约定。
 * F020：`mcp_info.status` 语义为 0 未测试 / 1 正常 / 2 异常，代码侧读回用 `?? 0`，
 * 但 DDL 原为DEFAULT 1 —— 任何绕过 mapper 的 INSERT 会把新 MCP 直接标成「已连通」。
 *
 * 本测试用真实 SQLite 内存库执行 init.sql 全文，验证：
 *  1. init.sql 可无错执行（语法正确）；
 *  2. mapper 读取的列在 init 建表后即存在；
 *  3. 关键默认值符合语义。
 * 建议后续接入 CI（报告 §1.19 原始处方）。
 */

const INIT_SQL = join(HERE, 'init.sql')

/** 极简 SQL 切分：忽略行注释/块注释/字符串内分号。 */
function splitStatements(sql: string): string[] {
  const out: string[] = []
  let buf = ''
  let inStr = false
  let inLine = false
  let inBlock = false
  for (let i = 0; i < sql.length; i++) {
    const c = sql[i]
    const n = sql[i + 1]
    if (inLine) {
      if (c === '\n') {
        inLine = false
        buf += c
      }
      continue
    }
    if (inBlock) {
      if (c === '*' && n === '/') {
        inBlock = false
        i++
      }
      continue
    }
    if (inStr) {
      buf += c
      if (c === "'") inStr = false
      continue
    }
    if (c === '-' && n === '-') {
      inLine = true
      i++
      continue
    }
    if (c === '/' && n === '*') {
      inBlock = true
      i++
      continue
    }
    if (c === "'") {
      inStr = true
      buf += c
      continue
    }
    if (c === ';') {
      if (buf.trim()) out.push(buf.trim())
      buf = ''
      continue
    }
    buf += c
  }
  if (buf.trim()) out.push(buf.trim())
  return out
}

function buildDb(): DatabaseSync {
  const db = new DatabaseSync(':memory:')
  for (const stmt of splitStatements(readFileSync(INIT_SQL, 'utf8'))) {
    db.exec(stmt)
  }
  return db
}

/**
 * 按列名排序取表结构（去掉 cid）。
 * 为什么不直接比 PRAGMA 原序：存量库走 `ALTER TABLE ADD COLUMN`，新列只能落在末尾，
 * 新库走 init.sql 的建表序——两路的**列集与列定义**必须相同，
 * **位置（cid）不是契约**（所有 SQL 都按列名取，没有按位取）。
 */
function colsByName(db: DatabaseSync, table: string): Array<Record<string, unknown>> {
  const rows = db.prepare(`PRAGMA table_info(${table})`).all() as Array<Record<string, unknown>>
  return rows
    .map(({ cid: _cid, ...rest }) => rest)
    .sort((a, b) => String(a.name).localeCompare(String(b.name)))
}

function buildUpdaterDb(): DatabaseSync {
  const db = new DatabaseSync(':memory:')
  for (const s of splitStatements(readFileSync(join(HERE, 'updater.sql'), 'utf8'))) {
    try {
      db.exec(s)
    } catch {
      /* 历史 ALTER 在未建表的空库上必然失败，幂等跳过即可 */
    }
  }
  return db
}

describe('DDL 单一事实源（F019 / F020）', () => {
  it('init.sql 可在空库上无错执行', () => {
    const stmts = splitStatements(readFileSync(INIT_SQL, 'utf8'))
    expect(stmts.length).toBeGreaterThan(50)
    const db = new DatabaseSync(':memory:')
    const failures: string[] = []
    for (const s of stmts) {
      try {
        db.exec(s)
      } catch (e) {
        failures.push(`${(e as Error).message} | ${s.slice(0, 80)}`)
      }
    }
    expect(failures, failures.join('\n')).toEqual([])
  })

  it('F019：agent_conversation_round.segments_json 建表即存在', () => {
    const rows = buildDb().prepare('PRAGMA table_info(agent_conversation_round)').all() as Array<{
      name: string
      type: string
    }>
    const hit = rows.find((r) => r.name === 'segments_json')
    expect(hit, 'segments_json 只在 updater.sql，破坏 DDL 单一事实源').toBeDefined()
    expect(hit!.type).toBe('TEXT')
  })

  it('F019：agent_squad.last_scheduled_at 建表即存在', () => {
    const rows = buildDb().prepare('PRAGMA table_info(agent_squad)').all() as Array<{
      name: string
      type: string
    }>
    const hit = rows.find((r) => r.name === 'last_scheduled_at')
    expect(hit, 'last_scheduled_at 只在 updater.sql，破坏 DDL 单一事实源').toBeDefined()
    expect(hit!.type).toBe('INTEGER')
  })

  it('F020：mcp_info.status 默认 0（未测试），省略字段插入不会误标为「正常」', () => {
    const db = buildDb()
    const cols = db.prepare('PRAGMA table_info(mcp_info)').all() as Array<{
      name: string
      dflt_value: string | null
    }>
    const st = cols.find((r) => r.name === 'status')
    expect(st).toBeDefined()
    expect(st!.dflt_value, 'DDL DEFAULT 1 会让新 MCP 显示为已连通（UI 绿灯误导）').toBe('0')

    db.exec(
      `INSERT INTO mcp_info (id, protocol_type, auth_type, created_at, updated_at)
       VALUES ('t-default', 'HTTP', 'none', 0, 0)`,
    )
    const row = db.prepare('SELECT status FROM mcp_info WHERE id = ?').get('t-default') as {
      status: number
    }
    expect(row.status).toBe(0)
  })

  it('F019：updater.sql 保留同名列（新库执行 ALTER 时走 duplicate column 幂等跳过）', () => {
    // 刻意不删updater 的 ALTER —— SqlService.updateTables 会捕获
    // "duplicate column name" 并安全跳过，删掉反而会让旧库失去迁移路径。
    const updater = readFileSync(join(HERE, 'updater.sql'), 'utf8')
    expect(updater).toMatch(/ALTER TABLE agent_conversation_round ADD COLUMN segments_json/i)
    expect(updater).toMatch(/ALTER TABLE agent_squad ADD COLUMN last_scheduled_at/i)
  })

  /**
   * v42（AgentStudio 升级 M0 运行身份）：运行实体表契约。
   *
   * 这里**执行** SQL 而不是匹配文本——目的是抓两类真错：
   *  ① `run.rs` / `agent-run-trace-mapper.ts` 里写的列名在 DDL 中不存在（tsc 与 cargo 都查不出）；
   *  ② 读侧 SELECT 的列与写侧 INSERT 的列对不上（如 `trace_persisted` 拼错 → 前端恒显示"无轨迹"）。
   * 注意：下方语句与两处代码手工同源，改列时三处一起改（`run.rs` 写侧、mapper 读侧、本用例）。
   */
  it('v42：agent_run 与资产快照表建表即就位，运行列表的四条读查询可执行', () => {
    const db = buildDb()
    for (const table of ['agent_run', 'agent_run_asset_pin']) {
      const cols = db.prepare(`PRAGMA table_info(${table})`).all() as Array<{ name: string }>
      expect(cols.length, `${table} 未随 init.sql 建出`).toBeGreaterThan(0)
    }
    const runCols = (db.prepare('PRAGMA table_info(agent_run)').all() as Array<{ name: string }>)
      .map((c) => c.name)
    for (const col of [
      'status',
      'ended_reason',
      'trace_persisted',
      'owner_pid',
      'prompt_tokens',
      'completion_tokens',
      'agent_name',
      'llm_model',
      'workspace',
    ]) {
      expect(runCols, `agent_run 缺列 ${col}（写侧 SQL 会整条失败）`).toContain(col)
    }

    // 写侧（与 run.rs::open_run_in 同形）→ 读侧（与 mapper 同形）闭环
    db.exec(
      `INSERT INTO agent_run (run_id, agent_id, agent_name, session_id, round_id, workspace,
                              llm_model, status, started_at, owner_pid, created_at)
       VALUES ('r-1','agt-1','验收角色','s-1','round-1','E:/ws','gpt-x','running',10,4242,10)`,
    )
    db.exec(
      `INSERT INTO agent_run_asset_pin (run_id, kind, ref_id, ref_name, digest)
       VALUES ('r-1','role','agt-1',NULL,'abcd1234ef567890')`,
    )

    const listed = db
      .prepare(
        `SELECT * FROM agent_run WHERE agent_id = ? ORDER BY started_at DESC LIMIT 50`,
      )
      .all('agt-1') as Array<Record<string, unknown>>
    expect(listed).toHaveLength(1)
    expect(listed[0].status).toBe('running')
    expect(listed[0].trace_persisted).toBe(0)

    const pinned = db
      .prepare(
        `SELECT kind, ref_id, ref_name, digest FROM agent_run_asset_pin
         WHERE run_id = ? ORDER BY kind, ref_id`,
      )
      .all('r-1') as Array<{ kind: string; digest: string }>
    expect(pinned[0].kind).toBe('role')
    expect(pinned[0].digest).toHaveLength(16)

    const grouped = db
      .prepare('SELECT status, COUNT(*) AS n FROM agent_run GROUP BY status')
      .all() as Array<{ status: string; n: number }>
    expect(grouped).toEqual([{ status: 'running', n: 1 }])
  })

  it('v42：updater.sql 建出的 agent_run 列集与 init.sql 完全一致', () => {
    // 存量库走 updater.sql、新库走 init.sql，两条路建出的表必须同形，
    // 否则升级用户会缺列（Rust INSERT 整条失败 → 运行记录对老库永远为空）。
    const fromInit = buildDb()
    const fromUpdater = buildUpdaterDb()
    for (const table of ['agent_run', 'agent_run_asset_pin']) {
      expect(colsByName(fromUpdater, table), `${table} 两路列集不同形`).toEqual(
        colsByName(fromInit, table),
      )
    }
  })

  /**
   * v46（AgentStudio 升级 M2 定义层）：角色版本表 / 角色×工程授权表 / 运行归属工程列。
   * 与 v42 同法——真执行，抓"代码里写的列名 DDL 里没有"这类 tsc 与 cargo 都查不出的错。
   */
  it('v46：定义层三件套建表即就位，写侧与读侧 SQL 同形可执行', () => {
    const db = buildDb()

    // ① agent_run.project_id 建表即存在（Rust 写侧多一个绑定，缺列则整条 INSERT 失败 ⇒ 运行列表对老库为空）
    const runCols = (db.prepare('PRAGMA table_info(agent_run)').all() as Array<{ name: string }>).map(
      (c) => c.name,
    )
    expect(runCols, 'agent_run 缺 project_id').toContain('project_id')

    // ② 两张新表随 init.sql 建出
    for (const table of ['agent_definition_revision', 'agent_project_ref']) {
      const cols = db.prepare(`PRAGMA table_info(${table})`).all() as Array<{ name: string }>
      expect(cols.length, `${table} 未随 init.sql 建出`).toBeGreaterThan(0)
    }

    // ③ 唯一约束真的挡得住重复落版（agent_definition_revision 靠它保证"一版一行"）
    db.exec(
      `INSERT INTO agent_definition_revision (id, agent_id, revision, definition, digest, source, created_at, updated_at)
       VALUES ('rev-1','agt-1',1,'# 角色定义','abcd1234ef567890','run',10,10)`,
    )
    expect(() =>
      db.exec(
        `INSERT INTO agent_definition_revision (id, agent_id, revision, definition, digest, source, created_at, updated_at)
         VALUES ('rev-2','agt-1',1,'# 角色定义','ffff1111eeee2222','run',11,11)`,
      ),
    ).toThrow(/UNIQUE/)

    // ④ 授权集合：写侧（mapper delete-then-insert）与读侧（带工程名回显）闭环
    db.exec(
      `INSERT INTO agent_project (id, name, root_path, last_active_at, created_at, updated_at)
       VALUES ('proj_a','后端','E:/api',10,10,10)`,
    )
    db.exec(
      `INSERT INTO agent_project_ref (id, agent_id, project_id, created_at, updated_at)
       VALUES ('apr-1','agt-1','proj_a',10,10)`,
    )
    const refs = db
      .prepare(
        `SELECT r.project_id, p.name AS project_name, p.root_path
         FROM agent_project_ref r LEFT JOIN agent_project p ON p.id = r.project_id
         WHERE r.agent_id = ? ORDER BY r.created_at DESC`,
      )
      .all('agt-1') as Array<{ project_id: string; project_name: string }>
    expect(refs).toEqual([{ project_id: 'proj_a', project_name: '后端', root_path: 'E:/api' }])

    // ⑤ 孤儿防护：工程被删后授权行必须能按 project_id 清掉（读侧 LEFT JOIN 会把孤儿显式暴露出来）
    db.exec(`DELETE FROM agent_project WHERE id = 'proj_a'`)
    const orphan = db
      .prepare(
        `SELECT r.project_id, p.id AS live FROM agent_project_ref r
         LEFT JOIN agent_project p ON p.id = r.project_id WHERE r.agent_id = ?`,
      )
      .all('agt-1') as Array<{ live: string | null }>
    expect(orphan[0].live, '工程已删但授权行还在——deleteProject 必须连带清理').toBeNull()
  })

  it('v46：updater.sql 建出的定义层表与 init.sql 完全一致', () => {
    // 同 v42 的理由：存量库只跑 updater.sql，两路不同形 = 升级用户缺表/缺列。
    const fromInit = buildDb()
    const fromUpdater = buildUpdaterDb()
    for (const table of ['agent_run', 'agent_definition_revision', 'agent_project_ref']) {
      expect(colsByName(fromUpdater, table), `${table} 两路不同形`).toEqual(
        colsByName(fromInit, table),
      )
    }
  })

  it('v46：SCHEMA_VERSION 与 updater.sql 末段版本号一致', () => {
    // SqlService.updateTables 拿 init.sql 的 SCHEMA_VERSION 当封存目标；
    // 末段版本落后 = 新写的 DDL 永远不会被重放到封版库上（v43 那次就是这么漏的）。
    const init = readFileSync(INIT_SQL, 'utf8')
    const version = /SCHEMA_VERSION:\s*(\d+)/.exec(init)?.[1]
    const updater = readFileSync(join(HERE, 'updater.sql'), 'utf8')
    const sections = [...updater.matchAll(/-{5,}\s*v(\d+)/g)].map((m) => Number(m[1]))
    expect(version, 'init.sql 没有 SCHEMA_VERSION 标记').toBe('50')
    expect(Math.max(...sections), 'updater.sql 末段版本号与 SCHEMA_VERSION 不一致').toBe(
      Number(version),
    )
  })

  /**
   * v47（AgentStudio 升级 T2 活体回路）：工程的"怎么算活着"声明 + 每次运行的检查结果台账。
   * 同样真执行：这类表引擎侧是 sqlx 直写、前端是 mapper 直读，两边列名靠人记，
   * 拼错就是"检查跑了但台账永远空"——tsc 与 cargo 都查不出来。
   */
  it('v47：活体检查列与结果表建表即就位，写读闭环可执行', () => {
    const db = buildDb()
    const projCols = (
      db.prepare('PRAGMA table_info(agent_project)').all() as Array<{ name: string }>
    ).map((c) => c.name)
    expect(projCols, 'agent_project 缺 health_checks').toContain('health_checks')

    const healthCols = (
      db.prepare('PRAGMA table_info(agent_run_health)').all() as Array<{ name: string }>
    ).map((c) => c.name)
    for (const col of [
      'run_id',
      'seq',
      'kind',
      'name',
      'command',
      'cwd',
      'exit_code',
      'timed_out',
      'duration_ms',
      'passed',
      'failures_json',
      'summary',
      'created_at',
    ]) {
      expect(healthCols, `agent_run_health 缺列 ${col}`).toContain(col)
    }

    db.exec(
      `INSERT INTO agent_project (id, name, root_path, last_active_at, created_at, updated_at, health_checks)
       VALUES ('proj_h','靶子工程','E:/h',1,1,1,
               '[{"kind":"test","name":"单测","command":"npx vitest run"}]')`,
    )
    // 引擎写侧（health.rs）同形
    db.exec(
      `INSERT INTO agent_run_health
       (run_id, seq, kind, name, command, cwd, exit_code, timed_out, duration_ms, passed, failures_json, summary, created_at)
       VALUES ('r-h',1,'test','单测','npx vitest run','E:/h',1,0,4200,0,
               '[{"file":"src/a.test.ts","line":12,"message":"expected 1 to be 2"}]','1 条失败',1)`,
    )
    // 读侧（agent-health-mapper 同形）：按 run 取序 + 带出工程名
    const rows = db
      .prepare(
        `SELECT h.*, p.name AS project_name FROM agent_run_health h
         LEFT JOIN agent_project p ON p.root_path = h.cwd WHERE h.run_id = ? ORDER BY h.seq`,
      )
      .all('r-h') as Array<{ passed: number; exit_code: number; project_name: string }>
    expect(rows).toHaveLength(1)
    expect(rows[0].passed).toBe(0)
    expect(rows[0].exit_code).toBe(1)
    expect(rows[0].project_name).toBe('靶子工程')

    // 主键防重：同一 run 的同一序号不得落两行（重放/并发写会让"哪条失败"变成猜）
    expect(() =>
      db.exec(
        `INSERT INTO agent_run_health (run_id, seq, kind, command, passed, created_at)
         VALUES ('r-h',1,'test','again',1,2)`,
      ),
    ).toThrow(/UNIQUE|PRIMARY/)

    // 最简写入必须成立：exit_code 允许 NULL（进程没跑成 ≠ 非 0），timed_out 默认 0
    db.exec(
      `INSERT INTO agent_run_health (run_id, seq, kind, command, passed, created_at)
       VALUES ('r-min',1,'build','cargo build',0,2)`,
    )
    const minimal = db
      .prepare('SELECT exit_code, timed_out, failures_json FROM agent_run_health WHERE run_id = ?')
      .get('r-min') as { exit_code: number | null; timed_out: number; failures_json: string | null }
    expect(minimal.exit_code).toBeNull()
    expect(minimal.timed_out).toBe(0)
    expect(minimal.failures_json).toBeNull()
  })

  it('v47：updater.sql 建出的活体表与 init.sql 完全一致', () => {
    const fromInit = buildDb()
    const fromUpdater = buildUpdaterDb()
    for (const table of ['agent_project', 'agent_run_health']) {
      expect(colsByName(fromUpdater, table), `${table} 两路不同形`).toEqual(
        colsByName(fromInit, table),
      )
    }
  })

  /**
   * v48（T3 可回退）：快照与运行的绑定列。
   * 这里防的是"前端按列名读、库里没这列"——`SELECT *` 不报错，
   * 但 `snapshot_stamp` 恒为 undefined，于是回退入口永远显示"无快照"，
   * 而磁盘上其实躺着能用的快照。
   */
  it('v48：agent_run 的快照坐标三列建表即就位，写入后读得回', () => {
    const db = buildDb()
    const cols = (db.prepare('PRAGMA table_info(agent_run)').all() as Array<{ name: string }>).map(
      (c) => c.name,
    )
    for (const col of ['snapshot_stamp', 'snapshot_files', 'snapshot_bytes']) {
      expect(cols, `agent_run 缺 ${col}（回退入口会永远显示"无快照"）`).toContain(col)
    }
    db.exec(
      `INSERT INTO agent_run (run_id, agent_id, status, started_at, created_at,
                              snapshot_stamp, snapshot_files, snapshot_bytes)
       VALUES ('r-s','agt-1','running',1,1,'20261203-181552123',42,1048576)`,
    )
    const row = db
      .prepare('SELECT snapshot_stamp, snapshot_files, snapshot_bytes FROM agent_run WHERE run_id = ?')
      .get('r-s') as { snapshot_stamp: string; snapshot_files: number; snapshot_bytes: number }
    expect(row).toEqual({ snapshot_stamp: '20261203-181552123', snapshot_files: 42, snapshot_bytes: 1048576 })

    // 未绑定工作区的运行必须能留 NULL——"没有快照"是真实状态，不是缺省值
    db.exec(
      `INSERT INTO agent_run (run_id, agent_id, status, started_at, created_at)
       VALUES ('r-n','agt-1','running',2,2)`,
    )
    const none = db
      .prepare('SELECT snapshot_stamp FROM agent_run WHERE run_id = ?')
      .get('r-n') as { snapshot_stamp: string | null }
    expect(none.snapshot_stamp).toBeNull()
  })
})

/**
 * v49（AgentStudio 升级 T3-b 逐块改动台账）：一次工具调用一行，块明细存 JSON。
 *
 * 这张表写侧在 Rust（`src-tauri/src/agent/change.rs` 的 sqlx 直写）、读侧在前端 mapper
 * （`src/core/mapper/agent-change-mapper.ts`），两边列名靠人记。拼错的症状是
 * 「改动确实发生了，但文件改动区永远空」——tsc 与 cargo 都查不出来，所以这里真执行 SQL。
 */
describe('DDL v49（T3-b 逐块改动台账）', () => {
  it('agent_run_change 建表即就位，写侧与读侧 SQL 同形可执行', () => {
    const db = buildDb()
    const cols = (
      db.prepare('PRAGMA table_info(agent_run_change)').all() as Array<{ name: string }>
    ).map((c) => c.name)
    for (const col of [
      'run_id',
      'seq',
      'tool',
      'path',
      'op',
      'added',
      'removed',
      'hunks_json',
      'reverted',
      'created_at',
    ]) {
      expect(cols, `agent_run_change 缺列 ${col}（Rust INSERT 整条失败 → 改动区恒空）`).toContain(col)
    }

    // 写侧：与 change.rs::insert_change 的列序同形
    db.exec(
      `INSERT INTO agent_run_change
       (run_id, seq, tool, path, op, added, removed, hunks_json, reverted, created_at)
       VALUES ('r-c',1,'native__edit_file','E:/ws/a.txt','edit',1,1,
               '{"created":false,"hunks":[{"oldStart":1,"old":["b\\n"],"newStart":1,"new":["B\\n"]}]}',0,10)`,
    )
    // 读侧：与 agent-change-mapper 同形（按 run 取整轮，按 seq 回看顺序）
    const rows = db
      .prepare(
        `SELECT run_id, seq, tool, path, op, added, removed, hunks_json, reverted
         FROM agent_run_change WHERE run_id = ? ORDER BY seq`,
      )
      .all('r-c') as Array<{ path: string; hunks_json: string; reverted: number }>
    expect(rows).toHaveLength(1)
    expect(rows[0].path).toBe('E:/ws/a.txt')
    expect(rows[0].reverted).toBe(0)
    // 块是 JSON 文本，撤销按 newStart 定位——所以行内容必须连换行符一起存回来
    expect(JSON.parse(rows[0].hunks_json).hunks[0]).toEqual({
      oldStart: 1,
      old: ['b\n'],
      newStart: 1,
      new: ['B\n'],
    })

    // 主键防重：同一 run 的同一 seq 不得落两行（撞号 = 撤销时会撤错一个文件）
    expect(() =>
      db.exec(
        `INSERT INTO agent_run_change (run_id, seq, tool, path, created_at)
         VALUES ('r-c',1,'native__write_file','E:/ws/b.txt',11)`,
      ),
    ).toThrow(/UNIQUE|PRIMARY/)
  })

  it('三个可空字段各自留 NULL：未知不许压成 0 或空块', () => {
    const db = buildDb()
    // 最简一行 = 「这个文件被动过，但没记块」：move / 二进制 / 单侧超 4000 行都走这里
    db.exec(
      `INSERT INTO agent_run_change (run_id, seq, tool, path, op, created_at)
       VALUES ('r-m',1,'native__move_path','E:/ws/old.txt','move',12)`,
    )
    const row = db
      .prepare('SELECT added, removed, hunks_json, reverted FROM agent_run_change WHERE run_id = ?')
      .get('r-m') as {
      added: number | null
      removed: number | null
      hunks_json: string | null
      reverted: number
    }
    expect(row.added, 'NULL 行数默认成 0 就会显示"改了但一行没动"').toBeNull()
    expect(row.removed).toBeNull()
    expect(row.hunks_json, '没有块还给撤销按钮，点下去就是拿空补丁写用户的文件').toBeNull()
    expect(row.reverted, 'reverted 默认必须是 0（未撤销）；默认 1 会让新改动显示成已撤销').toBe(0)
  })

  it('v49：updater.sql 建出的改动表与 init.sql 完全一致', () => {
    const fromInit = buildDb()
    const fromUpdater = buildUpdaterDb()
    expect(colsByName(fromUpdater, 'agent_run_change'), 'agent_run_change 两路不同形').toEqual(
      colsByName(fromInit, 'agent_run_change'),
    )
  })
})

/**
 * mapper 里的 SQL 是字符串：列名写错，tsc 与 cargo 都查不出来，症状是运行时整条查询 reject。
 *
 * 真机点验（WebView2 CDP）撞到的实例：`getTodayStats` 拿 `agent_squad_round.end_time` 数今日
 * 小分队轮次，而那张表根本没有 end_time 列 ⇒ 首页永久挂「部分数据加载失败」、
 * 「今日轮次 / Token」永久显示 `–`，而 `Promise.allSettled` 把错误吞掉、控制台一条都不打。
 *
 * 射程要说清楚：**只覆盖静态拼出来的语句**。含 `${}` 的动态 SQL 跳过（把占位符换成 `0`
 * 会让 `FROM ${t}`、`SET ${cols}` 变成语法错误，那是门禁自己假红，比没门禁更坏）；
 * 其中 `getTodayStats` 的四条按已知替换表还原后单独钉住——它就是上面那个 bug 的现场。
 */
describe('mapper SQL 的列名必须存在于真实 DDL', () => {
  const MAPPER_DIR = join(HERE, '../../core/mapper')
  /** 已知模板变量 → SQL 片段（值类统一给 0，表达式类给真的 SQL）。 */
  const KNOWN_SUBS: Record<string, string> = {
    DAY_START_SQL: "date('now','localtime')",
    zero: '0',
  }

  const staticSqlIn = (src: string): { sql: string; dynamic: boolean }[] =>
    [...src.matchAll(/`([\s\S]*?)`/g)]
      .map((m) => m[1])
      // 必须**以**语句动词开头，而不是「包含」——第一版用「包含」，结果把另一个文件里的
      // 事件名 'agent-token-update'（含 UPDATE）当成 SQL 拿去编译，机检自己造了个假红。
      .filter((b) => /^\s*(SELECT|INSERT|UPDATE|DELETE|WITH)\b/i.test(b))
      .map((sql) => ({ sql, dynamic: sql.includes('${') }))

  it('全部静态 mapper SQL 能在 init.sql 建出的库上编译', () => {
    const db = buildDb()
    const files = readdirSync(MAPPER_DIR).filter((f) => f.endsWith('.ts') && !f.endsWith('.test.ts'))
    let checked = 0
    const failures: string[] = []
    for (const f of files) {
      for (const { sql, dynamic } of staticSqlIn(readFileSync(join(MAPPER_DIR, f), 'utf8'))) {
        if (dynamic) continue
        checked += 1
        try {
          db.prepare(sql)
        } catch (e) {
          failures.push(`${f}: ${(e as Error).message}｜${sql.replace(/\s+/g, ' ').slice(0, 70)}`)
        }
      }
    }
    // 扫空了就是解析崩了（改了写法），必须变红而不是"零条全部通过"
    expect(checked, '一条静态 SQL 都没扫到，八成是提取方式失效').toBeGreaterThan(30)
    expect(failures, failures.join('\n')).toEqual([])
  })

  it('首页四条统计 SQL 都能编译（end_time 那个 bug 的定点回归）', () => {
    const db = buildDb()
    const src = readFileSync(join(MAPPER_DIR, 'workbench-mapper.ts'), 'utf8')
    const start = src.indexOf('export async function getTodayStats')
    expect(start, 'workbench-mapper 里找不到 getTodayStats').toBeGreaterThan(-1)
    const rest = src.slice(start + 10)
    const seg = rest.slice(0, rest.indexOf('export async function'))
    const bodies = staticSqlIn(seg).map((x) => x.sql)
    expect(bodies.length, '没扫到 getTodayStats 的查询').toBe(4)
    for (const b of bodies) {
      const sql = b.replace(/\$\{(\w+)\}/g, (_s, k) => KNOWN_SUBS[k] ?? '0')
      expect(() => db.prepare(sql), sql.replace(/\s+/g, ' ').slice(0, 70)).not.toThrow()
    }
  })
})

/**
 * v50（AgentStudio 升级 T5-b 运行中追加引导）：一句插话从入队到落地必须有确定下落。
 *
 * 与 v49 同一手法——写侧在 Rust（`src-tauri/src/agent/engine/guidance.rs` 的 sqlx 直写），
 * 列名是字符串，tsc 与 cargo 都查不出来。拼错的症状是「话确实投给模型了，审计里却查不到」，
 * 于是"这句到底说没说到"重新变成只能猜的事——那正是 T5 整批要治的毛病。
 */
describe('DDL v50（T5-b 运行中追加引导的审计）', () => {
  const COLS = [
    'id',
    'run_id',
    'agent_id',
    'session_id',
    'source',
    'content',
    'status',
    'created_at',
    'delivered_at',
  ]

  it('agent_run_inject 建表即就位，写侧与读侧 SQL 同形可执行', () => {
    const db = buildDb()
    const cols = (
      db.prepare('PRAGMA table_info(agent_run_inject)').all() as Array<{ name: string }>
    ).map((c) => c.name)
    for (const col of COLS) {
      expect(cols, `agent_run_inject 缺列 ${col}（Rust INSERT 整条失败 → 插话没有审计）`).toContain(col)
    }
    expect(cols.sort()).toEqual([...COLS].sort())

    // 写侧：与 guidance.rs::record_inject_in 的列序同形
    db.exec(
      `INSERT INTO agent_run_inject
       (id, run_id, agent_id, session_id, source, content, status, created_at)
       VALUES ('rnij-1','run-1','agt-1','sess-1','ui','改用 pytest 跑','queued',10)`,
    )
    // 读侧：与 guidance.rs::list_injects_of_run 同形
    const rows = db
      .prepare(
        'SELECT id, source, status, created_at FROM agent_run_inject WHERE run_id=? ORDER BY created_at, id',
      )
      .all('run-1') as Array<{ id: string; status: string }>
    expect(rows).toHaveLength(1)
    expect(rows[0].status).toBe('queued')
  })

  it('delivered_at 只在真投递时才有值：没投递过就不许盖上时刻', () => {
    const db = buildDb()
    db.exec(
      `INSERT INTO agent_run_inject (id, run_id, agent_id, source, content, status, created_at)
       VALUES ('rnij-2','run-2','agt-1','mcp','先看测试再看实现','queued',11)`,
    )
    const before = db
      .prepare('SELECT delivered_at FROM agent_run_inject WHERE id=?')
      .get('rnij-2') as { delivered_at: number | null }
    expect(before.delivered_at, '未投递却有投递时刻 = 审计在撒谎').toBeNull()

    // 无会话通道（纯 MCP 驱动）的插话必须能落 NULL，而不是塞一个假会话 id
    const noSession = db
      .prepare('SELECT session_id FROM agent_run_inject WHERE id=?')
      .get('rnij-2') as { session_id: string | null }
    expect(noSession.session_id).toBeNull()
  })

  it('status 与 source 无默认值：省略必须报错，不许兜成一个像"已送达"的值', () => {
    const db = buildDb()
    expect(() =>
      db.exec(
        `INSERT INTO agent_run_inject (id, run_id, agent_id, content, created_at)
         VALUES ('rnij-3','run-3','agt-1','少写两个必填字段',12)`,
      ),
    ).toThrow(/NOT NULL/)
  })

  it('主键防重：同一个 id 不得落两行（撞号会让一次排空把两条不同插话记成同一条）', () => {
    const db = buildDb()
    db.exec(
      `INSERT INTO agent_run_inject (id, run_id, agent_id, source, content, status, created_at)
       VALUES ('rnij-dup','run-4','agt-1','ui','第一句','queued',13)`,
    )
    expect(() =>
      db.exec(
        `INSERT INTO agent_run_inject (id, run_id, agent_id, source, content, status, created_at)
         VALUES ('rnij-dup','run-5','agt-1','ui','第二句','queued',14)`,
      ),
    ).toThrow(/UNIQUE|PRIMARY/)
  })

  it('v50：updater.sql 建出的插话表与 init.sql 完全一致', () => {
    const fromInit = buildDb()
    const fromUpdater = buildUpdaterDb()
    expect(colsByName(fromUpdater, 'agent_run_inject'), 'agent_run_inject 两路不同形').toEqual(
      colsByName(fromInit, 'agent_run_inject'),
    )
  })

  it('表名在 Rust 写侧与 DDL 只有一处定义（拼写漂移当场红）', () => {
    const rust = readFileSync(join(HERE, '../../../src-tauri/src/agent/engine/guidance.rs'), 'utf8')
    expect(rust).toContain('INSERT INTO agent_run_inject')
    expect(rust).toContain('UPDATE agent_run_inject SET')
    expect(rust).toContain('FROM agent_run_inject')
  })
})
