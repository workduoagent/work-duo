/**
 * 智能体的 SQL 数据访问层（mapper）。
 *
 * 约定：
 *  - 所有 SQL 增删改查集中在本目录（src/core/mapper），页面/组件不直接写 SQL；
 *  - SQL 行实体定义在 src/types/database.d.ts（AgentInfoRow / AgentMcpRefRow / AgentSkillRefRow）；
 *  - 驱动：@tauri-apps/plugin-sql（Tauri 2 官方 SQLite 插件）；
 *  - 连接统一经 src/core/db/SqlService.getDb() 获取（全局单例，已在 InitContext 启动时建表）；
 *  - 建表语句（DDL）集中在 src/assets/sql/init.sql，本文件不再持有 CREATE TABLE；
 *  - 表结构适配用户给出的 PostgreSQL 设计（agent_info），按项目约定做类型转换：
 *      int8 → TEXT UUID、jsonb → TEXT、bool → INTEGER、timestamp → epoch 毫秒；
 *  - 关联表的最小单元：
 *      agent_mcp_ref   ← 工具（tool_id → mcp_tool_definition.id），mcp_id 仅作分组冗余；
 *      agent_skill_ref ← 技能（skill_id → skill_info.id）；
 *    两张关联表在保存时「先删后插」，保证与向导勾选结果完全一致；
 *  - 非 Tauri 环境（浏览器 dev）回退 localStorage，保证可调试。
 */
import { isTauri } from '@/core/config'
import { normalizeAppearance } from '@/components/ui/pixel-agent'
import type {
  AgentInfo,
  AgentKbRef,
  AgentMcpToolRef,
  AgentRefCounts,
  AgentSkillRef,
  AgentUpsertInput,
  MemoryMode,
  RunMode,
} from '@/types/core'
import type {
  AgentDefinitionRevisionRow,
  AgentInfoRow,
  AgentKbRefRow,
  AgentMcpRefRow,
  AgentSkillRefRow,
} from '@/types/database'
import { getDb } from '@/core/db/SqlService'
import { safeParse } from './localFallback'
import { safeIso } from './safeTime'
// F024：localStorage 降级读写收敛到共享实现
import { lsList as lsRead, lsSave as lsWrite } from './localFallback'

/* ------------------------------------------------------------------ *
 * 行 <-> 领域模型 转换
 * ------------------------------------------------------------------ */


function toJson(v: Record<string, unknown> | undefined): string | null {
  if (!v || Object.keys(v).length === 0) return null
  return JSON.stringify(v)
}

function rowToAgent(r: AgentInfoRow): AgentInfo {
  return {
    id: r.id,
    logo: r.logo ?? undefined,
    // 形象配置：NULL=从未用形象设计生成过（或仅历史上传）；坏 JSON 归一化为默认（走 logo 回退展示）
    appearance: r.appearance ? normalizeAppearance(safeParse<unknown>(r.appearance, null)) : undefined,
    scenario: r.scenario ?? undefined,
    name: r.name,
    identifier: r.identifier,
    description: r.description ?? undefined,
    systemPrompt: r.system_prompt ?? undefined,
    welcomeMessage: r.welcome_message ?? undefined,
    llmId: r.llm_id ?? undefined,
    llmConfig: safeParse<Record<string, unknown> | null>(r.llm_config, null) ?? undefined,
    ttsId: r.tts_id ?? undefined,
    ttsConfig: safeParse<Record<string, unknown> | null>(r.tts_config, null) ?? undefined,
    sttId: r.stt_id ?? undefined,
    sttConfig: safeParse<Record<string, unknown> | null>(r.stt_config, null) ?? undefined,
    isActive: r.is_active === 1,
    autoToolExecMode: r.auto_tool_exec_mode === 1,
    allowSandbox: r.allow_sandbox === 1,
    memoryMode: (r.memory_mode as MemoryMode) ?? 'off',
    // 这一列如今只剩"失败时要不要问我"一个区分（never＝自动接管，其余＝挂起等决策）。
    // 历史值 'sensitive' 随计划关键词词表一起失效，读出来并入 'always'——两者在新判据下本就同义。
    planAutoApproveMode: r.plan_auto_approve_mode === 'never' ? 'never' : 'always',
    runMode: (r.run_mode as RunMode) ?? 'controlled',
    createdAt: safeIso(r.created_at),
    updatedAt: safeIso(r.updated_at),
  }
}

function rowToMcpRef(r: AgentMcpRefRow): AgentMcpToolRef {
  return {
    id: r.id,
    agentId: r.agent_id,
    mcpId: r.mcp_id,
    toolId: r.tool_id,
    isActive: r.is_active === 1,
    createdAt: safeIso(r.created_at),
    updatedAt: safeIso(r.updated_at),
  }
}

function rowToSkillRef(r: AgentSkillRefRow): AgentSkillRef {
  return {
    id: r.id,
    agentId: r.agent_id,
    skillId: r.skill_id,
    isActive: r.is_active === 1,
    createdAt: safeIso(r.created_at),
    updatedAt: safeIso(r.updated_at),
  }
}

/**
 * 生成智能体唯一标识：agent- + 8 位十六进制随机串。
 * 用于新建时 identifier 留空的情况（用户设计：「不填写就随机生成」）。
 */
export function generateAgentIdentifier(): string {
  const bytes = new Uint8Array(4)
  if (typeof crypto !== 'undefined' && crypto.getRandomValues) {
    crypto.getRandomValues(bytes)
  } else {
    for (let i = 0; i < bytes.length; i += 1) bytes[i] = Math.floor(Math.random() * 256)
  }
  const hex = Array.from(bytes)
    .map((b) => b.toString(16).padStart(2, '0'))
    .join('')
  return `agent-${hex}`
}

/* ------------------------------------------------------------------ *
 * 非 Tauri（浏览器 dev）回退：localStorage
 * ------------------------------------------------------------------ */

const LS_AGENT = 'work-duo:agents'
const LS_MCP = 'work-duo:agent-mcp-refs'
const LS_SKILL = 'work-duo:agent-skill-refs'

// F024：localStorage 降级分支的读写收敛到共享实现（此前本文件与
// agent-session-mapper 各写一份逐字相同���实现）。行为完全一致，
// 仅消除重复——改一处漏一处的风险。
// 命名保持 lsRead/lsWrite 以免改动 25 处调用点。

/* ------------------------------------------------------------------ *
 * 对外 CRUD（页面/组件只调这些）
 * ------------------------------------------------------------------ */

/** 列表（按创建时间倒序）。scenarioFilter 非空时按场景分类过滤。 */
/** 读取某智能体的服务器绑定（agent_server_ref）。 */
export async function listServerRefsByAgent(agentId: string): Promise<{ serverId: string; role: string }[]> {
  const db = await getDb()
  const rows = await db.select<{ server_id: string; role: string }[]>(
    'SELECT server_id, role FROM agent_server_ref WHERE agent_id = ? ORDER BY created_at ASC',
    [agentId],
  )
  return (rows ?? []).map((r) => ({ serverId: r.server_id, role: r.role }))
}

/**
 * 读取某智能体的授权工程（agent_project_ref，M2）。
 * 存的是「这个角色被允许进哪几个工程」，不是「这次运行在哪个工程」——后者在 agent_run.project_id。
 * LEFT JOIN 取名字：工程记录被删后授权行会残留成孤儿，这里宁可显示空名字也不让列表整条查不出来，
 * 孤儿清理由 deleteProject 负责。
 */
export async function listProjectRefsByAgent(
  agentId: string,
): Promise<{ projectId: string; name?: string; rootPath?: string }[]> {
  const db = await getDb()
  const rows = await db.select<{ project_id: string; name: string | null; root_path: string | null }[]>(
    `SELECT r.project_id, p.name, p.root_path
     FROM agent_project_ref r LEFT JOIN agent_project p ON p.id = r.project_id
     WHERE r.agent_id = ? ORDER BY r.created_at ASC`,
    [agentId],
  )
  return (rows ?? []).map((r) => ({
    projectId: r.project_id,
    name: r.name ?? undefined,
    rootPath: r.root_path ?? undefined,
  }))
}

export async function listAgents(scenarioFilter?: string): Promise<AgentInfo[]> {
  if (!isTauri) {
    return lsRead<AgentInfo>(LS_AGENT).filter(
      (a) => !scenarioFilter || a.scenario === scenarioFilter,
    )
  }
  const db = await getDb()
  const where = scenarioFilter ? 'WHERE scenario = ?' : ''
  const params = scenarioFilter ? [scenarioFilter] : []
  const rows = await db.select<AgentInfoRow[]>(
    `SELECT * FROM agent_info ${where} ORDER BY created_at DESC`,
    params,
  )
  return rows.map(rowToAgent)
}

/** 按 id 查询单个。 */
export async function getAgent(id: string): Promise<AgentInfo | undefined> {
  if (!isTauri) return lsRead<AgentInfo>(LS_AGENT).find((a) => a.id === id)
  const db = await getDb()
  const rows = await db.select<AgentInfoRow[]>('SELECT * FROM agent_info WHERE id = ?', [
    id,
  ])
  return rows[0] ? rowToAgent(rows[0]) : undefined
}

/** 列出某智能体已绑定的 MCP 工具（按创建时间升序）。 */
export async function listAgentMcpTools(
  agentId: string,
): Promise<AgentMcpToolRef[]> {
  if (!isTauri) {
    return lsRead<AgentMcpToolRef>(LS_MCP).filter((r) => r.agentId === agentId)
  }
  const db = await getDb()
  const rows = await db.select<AgentMcpRefRow[]>(
    'SELECT * FROM agent_mcp_ref WHERE agent_id = ? ORDER BY created_at ASC',
    [agentId],
  )
  return rows.map(rowToMcpRef)
}

/** 列出某智能体已编排的技能（按创建时间升序）。 */
export async function listAgentSkills(agentId: string): Promise<AgentSkillRef[]> {
  if (!isTauri) {
    return lsRead<AgentSkillRef>(LS_SKILL).filter((r) => r.agentId === agentId)
  }
  const db = await getDb()
  const rows = await db.select<AgentSkillRefRow[]>(
    'SELECT * FROM agent_skill_ref WHERE agent_id = ? ORDER BY created_at ASC',
    [agentId],
  )
  return rows.map(rowToSkillRef)
}

/** 列出某智能体绑定的知识库（按创建时间升序，第四期 K2）。 */
export async function listAgentKbs(agentId: string): Promise<AgentKbRef[]> {
  if (!isTauri) return []
  const db = await getDb()
  const rows = await db.select<AgentKbRefRow[]>(
    'SELECT * FROM agent_kb_ref WHERE agent_id = ? ORDER BY created_at ASC',
    [agentId],
  )
  return rows.map((r) => ({
    id: r.id,
    agentId: r.agent_id,
    kbId: r.kb_id,
    isActive: r.is_active === 1,
    createdAt: safeIso(r.created_at),
    updatedAt: safeIso(r.updated_at),
  }))
}

/**
 * 批量统计各智能体的工具数（MCP 工具 / 技能）。
 * 列表卡片展示用，一次查两张关联表后本地聚合，避免 N+1 查询。
 */
export async function getAgentRefCounts(): Promise<Record<string, AgentRefCounts>> {
  const acc: Record<string, AgentRefCounts> = {}
  const bump = (agentId: string, key: keyof AgentRefCounts) => {
    if (!acc[agentId]) acc[agentId] = { mcpTools: 0, skills: 0 }
    acc[agentId][key] += 1
  }

  if (!isTauri) {
    for (const r of lsRead<AgentMcpToolRef>(LS_MCP)) bump(r.agentId, 'mcpTools')
    for (const r of lsRead<AgentSkillRef>(LS_SKILL)) bump(r.agentId, 'skills')
    return acc
  }

  const db = await getDb()
  const mcpRows = await db.select<{ agent_id: string; n: number }[]>(
    'SELECT agent_id, COUNT(*) AS n FROM agent_mcp_ref GROUP BY agent_id',
  )
  for (const r of mcpRows) {
    if (!acc[r.agent_id]) acc[r.agent_id] = { mcpTools: 0, skills: 0 }
    acc[r.agent_id].mcpTools = r.n
  }
  const skillRows = await db.select<{ agent_id: string; n: number }[]>(
    'SELECT agent_id, COUNT(*) AS n FROM agent_skill_ref GROUP BY agent_id',
  )
  for (const r of skillRows) {
    if (!acc[r.agent_id]) acc[r.agent_id] = { mcpTools: 0, skills: 0 }
    acc[r.agent_id].skills = r.n
  }
  return acc
}

/**
 * 新建 / 更新智能体（主表 + 两张关联表，关联表先删后插）。返回最新列表。
 * identifier 重复由 UNIQUE 约束兜底，抛错由调用方提示。
 */
export async function upsertAgent(input: AgentUpsertInput): Promise<AgentInfo[]> {
  const now = Date.now()
  const isUpdate = Boolean(input.id)
  const id = input.id || crypto.randomUUID()

  // 半写入修复（#20260920001，2026-09-20 MCP 自测实锤）：此前 mcpTools/skillIds 缺失时
  // agent_info 已落库、后续遍历才抛 not iterable——留下无关联表的脏行且 identifier 占用
  // UNIQUE。数组字段必须在任何写库动作之前归一化。
  const mcpTools = Array.isArray(input.mcpTools) ? input.mcpTools : []
  const skillIds = Array.isArray(input.skillIds) ? input.skillIds : []
  const pluginIds = Array.isArray(input.pluginIds) ? input.pluginIds : []

  if (!isTauri) {
    const list = lsRead<AgentInfo>(LS_AGENT)
    const next: AgentInfo = {
      id,
      logo: input.logo,
      appearance: input.appearance,
      scenario: input.scenario,
      name: input.name,
      identifier: input.identifier,
      description: input.description,
      systemPrompt: input.systemPrompt,
      welcomeMessage: input.welcomeMessage,
      llmId: input.llmId,
      llmConfig: input.llmConfig,
      ttsId: input.ttsId,
      ttsConfig: input.ttsConfig,
      sttId: input.sttId,
      sttConfig: input.sttConfig,
      isActive: input.isActive ?? true,
      autoToolExecMode: input.autoToolExecMode ?? false,
      allowSandbox: input.allowSandbox ?? false,
      memoryMode: input.memoryMode ?? 'off',
      planAutoApproveMode: input.planAutoApproveMode ?? 'always',
      runMode: input.runMode ?? 'controlled',
      createdAt: isUpdate
        ? list.find((a) => a.id === id)?.createdAt ?? new Date(now).toISOString()
        : new Date(now).toISOString(),
      updatedAt: new Date(now).toISOString(),
    }
    const idx = list.findIndex((a) => a.id === id)
    if (idx >= 0) list[idx] = next
    else list.push(next)
    lsWrite(LS_AGENT, list)

    const mcpRefs = lsRead<AgentMcpToolRef>(LS_MCP).filter((r) => r.agentId !== id)
    mcpRefs.push(
      ...mcpTools.map((t) => ({
        id: crypto.randomUUID(),
        agentId: id,
        mcpId: t.mcpId,
        toolId: t.toolId,
        isActive: true,
        createdAt: new Date(now).toISOString(),
        updatedAt: new Date(now).toISOString(),
      })),
    )
    lsWrite(LS_MCP, mcpRefs)

    const skillRefs = lsRead<AgentSkillRef>(LS_SKILL).filter((r) => r.agentId !== id)
    skillRefs.push(
      ...skillIds.map((skillId) => ({
        id: crypto.randomUUID(),
        agentId: id,
        skillId,
        isActive: true,
        createdAt: new Date(now).toISOString(),
        updatedAt: new Date(now).toISOString(),
      })),
    )
    lsWrite(LS_SKILL, skillRefs)

    // 本地插件绑定（P2 新增；键与 plugin-mapper 的 localStorage 回退保持一致）
    const pluginRefs = lsRead<{ id: string; agentId: string; pluginId: string; isActive: boolean; createdAt: string; updatedAt: string }>('work-duo:agent-plugins').filter((r) => r.agentId !== id)
    pluginRefs.push(
      ...pluginIds.map((pluginId) => ({
        id: crypto.randomUUID(),
        agentId: id,
        pluginId,
        isActive: true,
        createdAt: new Date(now).toISOString(),
        updatedAt: new Date(now).toISOString(),
      })),
    )
    lsWrite('work-duo:agent-plugins', pluginRefs)
    return list
  }

  const db = await getDb()
  await db.execute(
    `INSERT INTO agent_info
       (id, logo, appearance, scenario, name, identifier, description, system_prompt, welcome_message,
        llm_id, llm_config, tts_id, tts_config, stt_id, stt_config,
        is_active, auto_tool_exec_mode, allow_sandbox, memory_mode, plan_auto_approve_mode, run_mode, created_at, updated_at)
     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
     ON CONFLICT(id) DO UPDATE SET
        logo                = excluded.logo,
        appearance          = excluded.appearance,
        scenario            = excluded.scenario,
        name                = excluded.name,
        identifier          = excluded.identifier,
        description         = excluded.description,
        system_prompt       = excluded.system_prompt,
        welcome_message     = excluded.welcome_message,
        llm_id              = excluded.llm_id,
        /*
         * M2-5：COALESCE 而不是直接覆盖。toJson(undefined) 返回 null，于是任何
         * 不带 llmConfig 的 upsert（外部 agent_ui_update 就是这条路径，
         * mcpBridge-validate.ts:69 把它当可选字段）都会把角色的私有参数副本整列写成 NULL——
         * 用户只是用外部工具改了个模型，温度/最大输出悄悄回到默认。
         * 区分口径：字段缺省＝这次没带，别动；空对象＝显式清空（向导里"沿用模型默认"就是这个值）。
         */
        llm_config          = COALESCE(excluded.llm_config, agent_info.llm_config),
        tts_id              = excluded.tts_id,
        tts_config          = excluded.tts_config,
        stt_id              = excluded.stt_id,
        stt_config          = excluded.stt_config,
        is_active           = excluded.is_active,
        auto_tool_exec_mode = excluded.auto_tool_exec_mode,
        allow_sandbox       = excluded.allow_sandbox,
        memory_mode         = excluded.memory_mode,
        plan_auto_approve_mode = excluded.plan_auto_approve_mode,
        run_mode            = excluded.run_mode,
        updated_at          = excluded.updated_at`,
    [
      id,
      input.logo ?? null,
      // 形象配置 JSON；未生成过存 NULL（保留「仅历史上传」语义，避免空对象覆盖）
      input.appearance ? JSON.stringify(input.appearance) : null,
      input.scenario ?? null,
      input.name,
      input.identifier,
      input.description ?? null,
      input.systemPrompt ?? null,
      input.welcomeMessage ?? null,
      input.llmId ?? null,
      toJson(input.llmConfig),
      input.ttsId ?? null,
      toJson(input.ttsConfig),
      input.sttId ?? null,
      toJson(input.sttConfig),
      (input.isActive ?? true) ? 1 : 0,
      (input.autoToolExecMode ?? false) ? 1 : 0,
      (input.allowSandbox ?? false) ? 1 : 0,
      input.memoryMode ?? 'off',
      input.planAutoApproveMode ?? 'always',
      input.runMode ?? 'controlled',
      now,
      now,
    ],
  )

  // 关联表：先删后插，保证与向导勾选结果完全一致
  await db.execute('DELETE FROM agent_mcp_ref WHERE agent_id = ?', [id])
  for (const t of mcpTools) {
    await db.execute(
      `INSERT INTO agent_mcp_ref (id, agent_id, mcp_id, tool_id, is_active, created_at, updated_at)
       VALUES (?, ?, ?, ?, 1, ?, ?)`,
      [crypto.randomUUID(), id, t.mcpId, t.toolId, now, now],
    )
  }

  await db.execute('DELETE FROM agent_skill_ref WHERE agent_id = ?', [id])
  for (const skillId of skillIds) {
    await db.execute(
      `INSERT INTO agent_skill_ref (id, agent_id, skill_id, is_active, created_at, updated_at)
       VALUES (?, ?, ?, 1, ?, ?)`,
      [crypto.randomUUID(), id, skillId, now, now],
    )
  }

  // 本地插件绑定（P2 新增）：先删后插，与向导勾选结果一致
  await db.execute('DELETE FROM agent_plugin_ref WHERE agent_id = ?', [id])
  for (const pluginId of pluginIds) {
    await db.execute(
      `INSERT INTO agent_plugin_ref (id, agent_id, plugin_id, is_active, created_at, updated_at)
       VALUES (?, ?, ?, 1, ?, ?)`,
      [crypto.randomUUID(), id, pluginId, now, now],
    )
  }

  // 知识库绑定（K2 第四期）：先删后插，与向导勾选结果一致。
  // ⚠️ 仅当调用方显式携带 kbIds 时才重写：外部工具（MCP agent_ui_update）不传该字段时
  // 保留现有绑定——否则一次外部更新会把 UI/MCP 侧配置的绑定静默清空（2026-09-25 实锤：
  // agent_server_bind 绑定后被一次换模型的 agent_ui_update 清掉，host__* 工具随之消失）。
  if (Array.isArray(input.kbIds)) {
    await db.execute('DELETE FROM agent_kb_ref WHERE agent_id = ?', [id])
    for (const kbId of input.kbIds) {
      await db.execute(
        `INSERT INTO agent_kb_ref (id, agent_id, kb_id, is_active, created_at, updated_at)
         VALUES (?, ?, ?, 1, ?, ?)`,
        [crypto.randomUUID(), id, kbId, now, now],
      )
    }
  }

  // 服务器绑定（服务器托管）：先删后插；第一个选中的为 primary（默认 Host）。
  // 同上：未显式携带 serverIds 时保留现有绑定（防外部更新静默清空）。
  if (Array.isArray(input.serverIds)) {
    await db.execute('DELETE FROM agent_server_ref WHERE agent_id = ?', [id])
    for (const [idx, serverId] of input.serverIds.entries()) {
      await db.execute(
        `INSERT INTO agent_server_ref (id, agent_id, server_id, role, cwd_override, created_at, updated_at)
         VALUES (?, ?, ?, ?, NULL, ?, ?)`,
        [crypto.randomUUID(), id, serverId, idx === 0 ? 'primary' : 'secondary', now, now],
      )
    }
  }

  // 授权工程（M2）：先删后插，与向导勾选一致。
  // 同 kbIds/serverIds 的教训：调用方没带这个字段时保留现有绑定，不许静默清空。
  if (Array.isArray(input.projectIds)) {
    await db.execute('DELETE FROM agent_project_ref WHERE agent_id = ?', [id])
    for (const projectId of input.projectIds) {
      await db.execute(
        `INSERT INTO agent_project_ref (id, agent_id, project_id, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?)`,
        [crypto.randomUUID(), id, projectId, now, now],
      )
    }
  }

  return listAgents()
}

/**
 * 读取角色定义的某一版正文（agent_definition_revision，M2）。
 * 版本行由引擎在起播建档时写入（见 src-tauri/src/agent/definition.rs），前端只读。
 * 返回 undefined 表示那一版不存在（老运行只有 16 位摘要、没有版本号）。
 */
export async function getDefinitionRevision(
  agentId: string,
  revision: number,
): Promise<{ revision: number; definition: string; digest: string; createdAt: number } | undefined> {
  const db = await getDb()
  const rows = await db.select<AgentDefinitionRevisionRow[]>(
    'SELECT id, agent_id, revision, definition, digest, source, created_at, updated_at \
     FROM agent_definition_revision WHERE agent_id = ? AND revision = ?',
    [agentId, revision],
  )
  const r = rows[0]
  return r
    ? { revision: r.revision, definition: r.definition, digest: r.digest, createdAt: r.created_at }
    : undefined
}
/** 删除智能体（级联清理各张关联表，含 M2 的授权工程）。返回最新列表。 */
export async function deleteAgent(id: string): Promise<AgentInfo[]> {
  if (!isTauri) {
    lsWrite(
      LS_AGENT,
      lsRead<AgentInfo>(LS_AGENT).filter((a) => a.id !== id),
    )
    lsWrite(
      LS_MCP,
      lsRead<AgentMcpToolRef>(LS_MCP).filter((r) => r.agentId !== id),
    )
    lsWrite(
      LS_SKILL,
      lsRead<AgentSkillRef>(LS_SKILL).filter((r) => r.agentId !== id),
    )
    // 本地插件绑定级联清理（P2 新增；键与 plugin-mapper 一致）
    lsWrite(
      'work-duo:agent-plugins',
      lsRead<{ id: string; agentId: string; pluginId: string }>('work-duo:agent-plugins').filter((r) => r.agentId !== id),
    )
    return lsRead<AgentInfo>(LS_AGENT)
  }
  const db = await getDb()
  await db.execute('DELETE FROM agent_mcp_ref WHERE agent_id = ?', [id])
  await db.execute('DELETE FROM agent_skill_ref WHERE agent_id = ?', [id])
  await db.execute('DELETE FROM agent_plugin_ref WHERE agent_id = ?', [id])
  await db.execute('DELETE FROM agent_kb_ref WHERE agent_id = ?', [id])
  // M2：授权工程绑定同样级联清理，否则工程页按 project_id 反查角色时会带出已删角色。
  await db.execute('DELETE FROM agent_project_ref WHERE agent_id = ?', [id])
  // M2：角色版本正文同样级联——它只服务于"那次运行用的是哪一版"，角色没了这些行就没人再读，
  // 但留着一堆孤儿 TEXT 会让库只涨不消（一次运行最多 3KB）。
  await db.execute('DELETE FROM agent_definition_revision WHERE agent_id = ?', [id])
  await db.execute('DELETE FROM agent_info WHERE id = ?', [id])
  return listAgents()
}

/** 仅切换启用状态（卡片右上角 Switch）。返回最新列表。 */
export async function setAgentActive(
  id: string,
  active: boolean,
): Promise<AgentInfo[]> {
  if (!isTauri) {
    const list = lsRead<AgentInfo>(LS_AGENT).map((a) =>
      a.id === id ? { ...a, isActive: active, updatedAt: new Date().toISOString() } : a,
    )
    lsWrite(LS_AGENT, list)
    return list
  }
  const db = await getDb()
  await db.execute(
    'UPDATE agent_info SET is_active = ?, updated_at = ? WHERE id = ?',
    [active ? 1 : 0, Date.now(), id],
  )
  return listAgents()
}
