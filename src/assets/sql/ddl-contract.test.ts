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
    expect(version, 'init.sql 没有 SCHEMA_VERSION 标记').toBe('54')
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
    expect(bodies.length, '没扫到 getTodayStats 的查询').toBe(3)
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


/**
 * v51（AgentStudio 升级 T5-c 断点续跑 + 收割器统一）两条加列。
 *
 * 这一版的特别之处是它**同时服务两个判据**，所以两段都要真执行：
 *  ① `agent_run.resumed_from`：续跑算新一次运行（方案 E.4 #1）。读侧是运行记录页
 *     （`SELECT r.*` + `RunItem.resumedFrom`），写侧是 Rust `run::open_run_in`——
 *     列名两边都是字符串，tsc 与 cargo 都查不出来；拼错的形态是"续跑行显示不出来源"，
 *     台账就退化成"两次运行看不出关系"。
 *  ② `agent_conversation_round.owner_pid`：轮次收割从此按归属判无主（方案 E.4 #4），
 *     与 `agent_run.owner_pid` 同一条纪律。写侧 `round_compactor::claim_round`。
 */
describe('DDL v51（T5-c 续跑来源与轮次归属）', () => {
  it('agent_run.resumed_from 建表即就位，NULL 与来源行读得区分', () => {
    const db = buildDb()
    const cols = (db.prepare('PRAGMA table_info(agent_run)').all() as Array<{ name: string }>).map(
      (c) => c.name,
    )
    expect(cols, 'agent_run 缺 resumed_from（续跑行与原始行再也分不开）').toContain('resumed_from')

    db.exec(
      `INSERT INTO agent_run (run_id, agent_id, status, started_at, created_at)
       VALUES ('r-orig','agt-1','blocked',1,1)`,
    )
    db.exec(
      `INSERT INTO agent_run (run_id, agent_id, status, started_at, created_at, resumed_from)
       VALUES ('r-resume','agt-1','running',2,2,'r-orig')`,
    )
    // 写侧 open_run_in 的那条"普通运行写 NULL 而不是空串"必须真能区分：
    // 空串会让 WHERE resumed_from = ? 把没续跑过的行也算进结果。
    const orig = db
      .prepare('SELECT resumed_from FROM agent_run WHERE run_id = ?')
      .get('r-orig') as { resumed_from: string | null }
    expect(orig.resumed_from).toBeNull()
    const byOrigin = db
      .prepare('SELECT run_id FROM agent_run WHERE resumed_from = ? ORDER BY run_id')
      .all('r-orig') as Array<{ run_id: string }>
    expect(byOrigin.map((r) => r.run_id)).toEqual(['r-resume'])
    expect(
      (db.prepare("SELECT run_id FROM agent_run WHERE resumed_from = ''").all() as unknown[]).length,
      '空串不该匹配到任何行（NULL 才是"没有来源"）',
    ).toBe(0)
  })

  it('agent_conversation_round.owner_pid 建表即就位，认领写的是进程号', () => {
    const db = buildDb()
    const cols = (
      db.prepare('PRAGMA table_info(agent_conversation_round)').all() as Array<{ name: string }>
    ).map((c) => c.name)
    expect(cols, '轮次表缺 owner_pid（收割器无法判归属，E.4 #4 的统一就落空）').toContain(
      'owner_pid',
    )
    db.exec(
      `INSERT INTO agent_conversation_session (id, session_name, agent_code, created_at, updated_at)
       VALUES ('s-1','归属用例','agt-1',1,1)`,
    )
    db.exec(
      `INSERT INTO agent_conversation_round (id, session_id, round_index, raw_messages_json, start_time, created_at, updated_at)
       VALUES ('r-1','s-1',0,'',1,1,1)`,
    )
    // 主路径清扫语句（与 round_compactor.rs 同形）：本进程的行不许被盖 end_time
    const me = 424242
    db.exec(`UPDATE agent_conversation_round SET owner_pid = ${me} WHERE id = 'r-1'`)
    db.exec(
      `UPDATE agent_conversation_round SET end_time = 999
       WHERE end_time IS NULL AND (owner_pid IS NULL OR owner_pid <> ${me})`,
    )
    const mine = db.prepare('SELECT end_time FROM agent_conversation_round WHERE id = ?').get('r-1') as {
      end_time: number | null
    }
    expect(mine.end_time, '本进程认领的一轮被清扫收尾了').toBeNull()

    db.exec(
      `INSERT INTO agent_conversation_round (id, session_id, round_index, raw_messages_json, start_time, owner_pid, created_at, updated_at)
       VALUES ('r-2','s-1',1,'',1,999,1,1)`,
    )
    db.exec(
      `INSERT INTO agent_conversation_round (id, session_id, round_index, raw_messages_json, start_time, created_at, updated_at)
       VALUES ('r-3','s-1',2,'',1,1,1)`,
    )
    db.exec(
      `UPDATE agent_conversation_round SET end_time = 1000
       WHERE end_time IS NULL AND (owner_pid IS NULL OR owner_pid <> ${me})`,
    )
    const closed = db
      .prepare("SELECT id FROM agent_conversation_round WHERE end_time IS NOT NULL ORDER BY id")
      .all() as Array<{ id: string }>
    expect(closed.map((r) => r.id), '异进程的与无归属的都必须收敛').toEqual(['r-2', 'r-3'])
  })

  it('v51：两路 DDL 建出的表列集一致（新增列不许只写进一路）', () => {
    const fromInit = buildDb()
    const fromUpdater = buildUpdaterDb()
    expect(colsByName(fromUpdater, 'agent_run'), 'agent_run 两路不同形').toEqual(
      colsByName(fromInit, 'agent_run'),
    )
    expect(
      colsByName(fromUpdater, 'agent_conversation_round'),
      'agent_conversation_round 两路不同形',
    ).toEqual(colsByName(fromInit, 'agent_conversation_round'))
  })

  it('表名与列名在 Rust 写侧只有一处定义（拼写漂移当场红）', () => {
    const rust = readFileSync(
      join(HERE, '../../../src-tauri/src/agent/run.rs'),
      'utf8',
    )
    expect(rust).toContain('created_at, resumed_from)')
    expect(rust).toContain('pub resumed_from: Option<&')
    const rc = readFileSync(
      join(HERE, '../../../src-tauri/src/agent/engine/round_compactor.rs'),
      'utf8',
    )
    expect(rc).toContain('UPDATE agent_conversation_round SET owner_pid = ? WHERE id = ?')
    expect(rc).toContain('WHERE end_time IS NULL AND (owner_pid IS NULL OR owner_pid <> ?)')
  })
})

/**
 * 🔴 升级路径闸门：init.sql 是**每次启动**都执行的，所以它在"上一版已有的库"上必须无错跑完。
 *
 * 真机踩出来的（2026-12-04，v51）：我在 init.sql 的 agent_run 段后面加了
 * `CREATE INDEX ... ON agent_run (resumed_from, ...)`。新库没事（建表时就带这列），
 * 但存量库里 `CREATE TABLE IF NOT EXISTS` 整条被跳过 ⇒ 该列此时不存在 ⇒ 索引报
 * `no such column` ⇒ `initTables` 抛出（`runScriptLineByLine` 的兜底是 rethrow）⇒
 * `InitContext` 停在 `updateTables` 之前 ⇒ **v51 迁移永远轮不到**，库卡在 user_version=50。
 * 这条判据就是把"依赖新列的索引只能写在 ALTER 之后"从口头纪律变成机检。
 *
 * 写法刻意不写死 v51：它自己从 updater.sql 末段解析本版新增的列，
 * 下一版加列时不用改这里（写死的清单就是下一次腐烂点）。
 */
describe('DDL 升级路径（存量库重放 init.sql）', () => {
  it('把本版新增的列撤掉后，init.sql 全文仍须无错执行', () => {
    const db = buildDb()
    const updater = readFileSync(join(HERE, 'updater.sql'), 'utf8')
    // 取最后一个 `----- vNNN` 段 = 本版的迁移语句
    const sections = [...updater.matchAll(/-{5,}\s*v(\d+)/g)]
    expect(sections.length, 'updater.sql 里没有版本段').toBeGreaterThan(0)
    const last = sections[sections.length - 1]
    const tail = updater.slice(last.index)
    const added = [...tail.matchAll(/ALTER\s+TABLE\s+(\w+)\s+ADD\s+COLUMN\s+(\w+)/gi)].map((m) => ({
      table: m[1],
      column: m[2],
    }))
    // v52 起允许纯 DROP 段（T8 移除小分队没有新列）：无 ADD COLUMN 时不退化成空跑判定，
    // 直接落到下面的 init.sql 全文执行校验。
    if (added.length === 0) {
      expect(() => db.exec(readFileSync(INIT_SQL, 'utf8')), 'init.sql 全文执行失败').not.toThrow()
      return
    }

    for (const { table, column } of added) {
      // 模拟"升级前那一刻"的库：表在、这一列还不在。
      db.exec(`ALTER TABLE ${table} DROP COLUMN ${column}`)
    }
    // 依赖该列的索引也会随之失效，先按 init.sql 自己的顺序重放——报错就是它引用了不存在的列。
    let failure: string | null = null
    for (const stmt of splitStatements(readFileSync(INIT_SQL, 'utf8'))) {
      try {
        db.exec(stmt)
      } catch (e) {
        failure = `${(e as Error).message} <- ${stmt.slice(0, 90).replace(/\s+/g, ' ')}`
        break
      }
    }
    expect(
      failure,
      `init.sql 在缺 ${added.map((a) => `${a.table}.${a.column}`).join(' / ')} 的存量库上报错——` +
        '新列相关的索引/约束必须写在 updater.sql 的 ALTER 之后，不能留在 init.sql（会让迁移永远跑不到）',
    ).toBeNull()
  })

  /**
   * v53（API 直连改造 B08）：models.api_protocol 列写读闭环。
   * 这类列引擎侧 sqlx 直读（config_loader 的 SELECT）、前端 mapper 直读，两边列名靠人记，
   * 拼错就是"配了协议但永远按 openai 发"——tsc 与 cargo 都查不出来，只有真建表能钉住。
   * 存量库模拟沿"升级前那一刻"用例的路子：按 init.sql 建全表 → DROP 新列 →
   * 重放 updater.sql 的 v53 段 → 列集与 init.sql 全表一致、默认值显式。
   * （不能对 buildUpdaterDb 比对：它从空库起跑，models 只有 ALTER 段、表根本建不出来。）
   */
  it('v53：models.api_protocol 存量库重放补列，两路同形，默认 openai 非空串', () => {
    const initCols = colsByName(buildDb(), 'models')
    const col = initCols.find((c) => c.name === 'api_protocol')
    expect(col, 'init.sql 的 models 缺 api_protocol 列').toBeTruthy()
    // 默认值必须是 'openai' 而不是 ''：空串会让 LlmProtocol::parse 落默认档时
    // 无法区分"老库缺列"与"明确配了空值"，warn 点名也就无从谈起。
    expect(col!.dflt_value, 'api_protocol 默认值应为 openai（缺省档必须显式）').toBe("'openai'")

    // 存量库重放：建全表 → 删新列 → 跑 updater.sql 的 v53 段 → 与 init.sql 同形
    const legacy = buildDb()
    legacy.exec('ALTER TABLE models DROP COLUMN api_protocol')
    const v53Stmts = splitStatements(readFileSync(join(HERE, 'updater.sql'), 'utf8')).filter((s) =>
      /v53/.test(s) || /ADD COLUMN api_protocol/.test(s),
    )
    expect(v53Stmts.length, 'updater.sql 缺 v53/api_protocol ALTER 段').toBeGreaterThan(0)
    for (const s of v53Stmts) {
      if (/^ALTER/i.test(s)) legacy.exec(s)
    }
    expect(colsByName(legacy, 'models'), '存量库重放后 models 列集与 init.sql 不一致').toEqual(initCols)

    // 写读闭环：两协议各插一行，读回验证
    legacy.exec(
      `INSERT INTO models (id, provider, name, model_name, base_url, api_key, category, created_at, updated_at, api_protocol)
       VALUES ('m1','p','n1','gpt-x','https://a/v1','k','chat',1,1,'openai'),
              ('m2','p','n2','ds-x','https://api.deepseek.com/anthropic','k','chat',1,1,'anthropic')`,
    )
    const rows = legacy
      .prepare('SELECT model_name, api_protocol FROM models ORDER BY id')
      .all() as Array<{ model_name: string; api_protocol: string }>
    expect(rows).toEqual([
      { model_name: 'gpt-x', api_protocol: 'openai' },
      { model_name: 'ds-x', api_protocol: 'anthropic' },
    ])
  })

  /**
   * v54（CLI 智能体接入 B18-A）：agent_info 的 runtime_kind / cli_config 两列写读闭环。
   * 机制与判据照 v53 那条（存量库模拟沿"升级前那一刻"的路子：按 init.sql 建全表 →
   * DROP 新列 → 重放 updater.sql 的 v54 段 → 列集与 init.sql 全表一致、默认值显式）。
   * 为什么这两列值得钉：读侧是 config_loader 的 `get_str(&row, "runtime_kind")`，
   * 列名拼错**不会报错**——get_str 对不存在的列回空串 → parse 落默认档，
   * 结果是"接了 CLI 智能体但永远按 LLM 跑"，tsc 与 cargo 都查不出来，只有真建表能钉住。
   * （不能对 buildUpdaterDb 比对：它从空库起跑，agent_info 只有 ALTER 段、表根本建不出来。）
   */
  it('v54：agent_info 的 runtime_kind / cli_config 存量库重放补列，两路同形，默认 llm 非空串', () => {
    const initCols = colsByName(buildDb(), 'agent_info')
    const kind = initCols.find((c) => c.name === 'runtime_kind')
    const cfg = initCols.find((c) => c.name === 'cli_config')
    expect(kind, 'init.sql 的 agent_info 缺 runtime_kind 列').toBeTruthy()
    expect(cfg, 'init.sql 的 agent_info 缺 cli_config 列').toBeTruthy()
    // 默认值必须是 'llm' 而不是 ''：空串让 RuntimeKind::parse 落默认档时
    // 无法区分"老库缺列"与"明确配了空值"，config_loader 的 warn 点名也就无从谈起（v53 同款理由）。
    expect(kind!.dflt_value, "runtime_kind 默认值应为 'llm'（缺省档必须显式）").toBe("'llm'")
    // cli_config 必须可空：LLM 形态的智能体压根没有 CLI 配置，NOT NULL 会让存量 INSERT 全线报错。
    expect(cfg!.notnull, 'cli_config 不许带 NOT NULL（LLM 形态恒为 NULL）').toBe(0)

    // 存量库重放：建全表 → 删两列 → 跑 updater.sql 的 v54 段 → 与 init.sql 同形
    const legacy = buildDb()
    legacy.exec('ALTER TABLE agent_info DROP COLUMN runtime_kind')
    legacy.exec('ALTER TABLE agent_info DROP COLUMN cli_config')
    const v54Stmts = splitStatements(readFileSync(join(HERE, 'updater.sql'), 'utf8')).filter((s) =>
      /ADD COLUMN runtime_kind/.test(s) || /ADD COLUMN cli_config/.test(s),
    )
    expect(v54Stmts.length, 'updater.sql 缺 v54 的 agent_info ADD COLUMN 段（两列各一条）').toBe(2)
    for (const s of v54Stmts) legacy.exec(s)
    expect(
      colsByName(legacy, 'agent_info'),
      '存量库重放后 agent_info 列集与 init.sql 不一致',
    ).toEqual(initCols)

    // 写读闭环：省略两列的旧式 INSERT（存量角色）与显式 cli 各一行
    legacy.exec(
      `INSERT INTO agent_info (id, name, identifier, created_at, updated_at) VALUES ('a1','n1','i1',1,1)`,
    )
    legacy.exec(
      `INSERT INTO agent_info (id, name, identifier, created_at, updated_at, runtime_kind, cli_config)
       VALUES ('a2','n2','i2',1,1,'cli','{"entryId":"cli-1","command":"node"}')`,
    )
    const rows = legacy
      .prepare('SELECT id, runtime_kind, cli_config FROM agent_info ORDER BY id')
      .all() as Array<{ id: string; runtime_kind: string; cli_config: string | null }>
    expect(rows).toEqual([
      { id: 'a1', runtime_kind: 'llm', cli_config: null },
      { id: 'a2', runtime_kind: 'cli', cli_config: '{"entryId":"cli-1","command":"node"}' },
    ])
  })
})
