-- ============================================================
-- Work Duo 本地数据库版本更新脚本
-- 仅在「非首启」（app_config.first_load = 'false'）时执行。
-- 后续软件版本更新、附带表 / 字段变更时，在此集中追加 SQL。
-- InitContext 会安全跳过已存在的表 / 字段（重复执行不报错）。
-- 版本封存（台账 S11）：每次 DDL 变更除在此追加语句外，还须把 init.sql 头部
-- `SCHEMA_VERSION: N` 递增为相同版本号——updateTables 在全部语句执行成功后
-- `PRAGMA user_version = N` 封存，已封版的库不再重复重放本文件。
-- 注意：语句经状态机按分号切分，字符串/注释内的分号是安全的；
-- 但请勿使用 CREATE TRIGGER ... BEGIN...END（体内分号仍会误切）。
-- （以下为已落地的历史变更，按时间顺序追加即可。）

-- ---------- v1：模型新增 Tool/Function Calling 能力标记字段 ----------
-- 存量库（已建表但无该列）通过本语句补齐；updateTables 已安全忽略「duplicate column name」，
-- 故重复执行不会报错。新装库在 init.sql 建表时即包含该列。
ALTER TABLE models ADD COLUMN tool_calls INTEGER NOT NULL DEFAULT 0;

-- ---------- v2：技能表新增 SKILL.md / 启用状态 字段 ----------
-- instruction 与 SKILL.md 是两个独立字段：前者是技能级指令，后者是落盘的 SKILL.md 文件内容。
-- 存量库（已建表但无这些列）通过本语句补齐；重复执行会被安全跳过。
ALTER TABLE skill_info ADD COLUMN skill_markdown TEXT;
ALTER TABLE skill_info ADD COLUMN status INTEGER NOT NULL DEFAULT 1;

-- ---------- v3：MCP 服务表新增请求超时字段（秒） ----------
-- 用于连通性测试 / 工具调用时按服务自定义超时（默认 120s，原写死 15s）。
-- 存量库（已建表但无该列）通过本语句补齐；重复执行会被安全跳过。
ALTER TABLE mcp_info ADD COLUMN timeout_sec INTEGER NOT NULL DEFAULT 120;

-- ---------- v4：撤销 LLM 场景分类字典（模型分类回归固定枚举） ----------
-- 任务一把模型大类并入 scenario_category(scope='LLM')，但模型分类直接决定动态表单结构，
-- 须与代码参数接口 / createEmptyModel 分支严格对应，不应由字典托管。
-- 此处清理存量库中的 LLM 字典行（幂等，重复执行无副作用；新装库在 init.sql 已不再播种 LLM 行）。
DELETE FROM scenario_category WHERE scope = 'LLM';

-- ---------- v5：知识库表新增 logo 字段 ----------
-- knowledge_base 在 init.sql 建表时已含 logo（TEXT，可空），但存量库（在 logo 列加入建表语句之前已创建）
-- 实际表结构缺少该列，新建知识库时 INSERT 含 logo 会报 "table knowledge_base has no column named logo"。
-- 存量库通过本语句补齐；重复执行会被 updateTables 安全跳过（duplicate column name）。
ALTER TABLE knowledge_base ADD COLUMN logo TEXT;

-- ---------- v6：知识库表冗余 file_count / file_size（避免 LEFT JOIN 聚合漂移） ----------
-- 列表/详情页直读这两列，由 refreshAssets / createKnowledgeBase 写 knowledge_asset 后回写。
-- 存量库（建表时无该列）通过本语句补齐；重复执行会被 updateTables 安全跳过（duplicate column name）。
ALTER TABLE knowledge_base ADD COLUMN file_count INTEGER NOT NULL DEFAULT 0;
ALTER TABLE knowledge_base ADD COLUMN file_size INTEGER NOT NULL DEFAULT 0;

-- ---------- v7：智能体表新增「是否允许使用沙箱环境」开关字段 ----------
-- 对应 init.sql 已建表即含该列；存量库（在 allow_sandbox 加入建表语句之前已创建）实际表结构缺少该列，
-- 新建/更新智能体时 INSERT 含 allow_sandbox 会报 "table agent_info has no column named allow_sandbox"。
-- 存量库通过本语句补齐；重复执行会被 updateTables 安全跳过（duplicate column name）。
ALTER TABLE agent_info ADD COLUMN allow_sandbox INTEGER NOT NULL DEFAULT 0;
-- 记忆模式开关：off=关闭 / active=主动 / forced=强制。默认 off，兼容存量智能体（老数据无记忆能力）。
ALTER TABLE agent_info ADD COLUMN memory_mode TEXT NOT NULL DEFAULT 'off';

-- ---------- v8：新增智能体会话表与对话轮次表 ----------
-- 对应 Web 端 PostgreSQL 设计转本地 SQLite，用于在单个智能体调试页持久化会话/轮次。
CREATE TABLE IF NOT EXISTS agent_conversation_session
(
    id             TEXT    PRIMARY KEY,
    session_name   TEXT,
    agent_code     TEXT    NOT NULL,
    start_time     INTEGER,
    end_time       INTEGER,
    status         TEXT    NOT NULL DEFAULT 'RUNNING',
    error_message  TEXT,
    is_collection  INTEGER NOT NULL DEFAULT 0,
    is_top         INTEGER NOT NULL DEFAULT 0,
    is_archive     INTEGER NOT NULL DEFAULT 0,
    from_site      TEXT    NOT NULL DEFAULT 'DEBUG_CHAT',
    summary        TEXT,
    created_at     INTEGER NOT NULL,
    updated_at     INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_agent_session_agent ON agent_conversation_session(agent_code, created_at DESC);

CREATE TABLE IF NOT EXISTS agent_conversation_round
(
    id                 TEXT    PRIMARY KEY,
    session_id         TEXT    NOT NULL,
    llm_code           TEXT,
    round_index        INTEGER NOT NULL,
    user_question      TEXT,
    thinking_content   TEXT,
    assistant_answer    TEXT,
    tool_calls_summary TEXT,
    input_tokens       INTEGER,
    output_tokens      INTEGER,
    start_time         INTEGER,
    end_time           INTEGER,
    created_at         INTEGER NOT NULL,
    updated_at         INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_agent_round_session ON agent_conversation_round(session_id, round_index);

-- ---------- v9：智能体会话表新增 token 累计字段 ----------
-- total_prompt_tokens：累计提示词（输入）token，total_completion_tokens：累计对话（输出）token。
-- 二者之和近似「已占用的上下文总量」，用于底部环形图回显「已消耗 / 上下文限制」占比，
-- 以及超出限制时触发后端上下文压缩。
-- 存量库（在这两个字段加入建表语句之前已创建）实际表结构缺少该列，
-- 新建/更新会话时 UPDATE 含该列会报 "table agent_conversation_session has no column named ..."。
-- 存量库通过本语句补齐；重复执行会被 updateTables 安全跳过（duplicate column name）。
ALTER TABLE agent_conversation_session ADD COLUMN total_prompt_tokens INTEGER NOT NULL DEFAULT 0;
ALTER TABLE agent_conversation_session ADD COLUMN total_completion_tokens INTEGER NOT NULL DEFAULT 0;

-- ---------- v9（续）：智能体会话表新增 tools_tokens 字段 ----------
-- 工具/Skill 定义占用的上下文 token 数。理论固定，除非用户中途移除 Skill / 停用 MCP
-- （此时应在前端相应下调该值）。用于环形图悬浮明细的「工具占比」。
ALTER TABLE agent_conversation_session ADD COLUMN tools_tokens INTEGER NOT NULL DEFAULT 0;

-- ---------- v10：智能体会话表新增摘要覆盖轮数（滑动窗口压缩用） ----------
-- summary_round_count：已被压缩摘要覆盖的轮次数，用于上下文滑动窗口增量合并，
-- 避免每轮都重新压缩全部历史（节省 LLM 调用、保留既有摘要质量）。
-- 存量库通过本语句补齐；重复执行会被 updateTables 安全跳过（duplicate column name）。
ALTER TABLE agent_conversation_session ADD COLUMN summary_round_count INTEGER NOT NULL DEFAULT 0;

-- ---------- v11：后台滚动压缩（Rolling Compaction）所需字段 ----------
-- total_turns：会话累计执行的轮次数，用于判断「未压缩轮数 = total_turns - summary_round_count
--   是否达到触发阈值（通常为 5）」，驱动后台 Tokio 异步任务向前滚动合并旧轮次进 summary。
-- 存量库通过本语句补齐；重复执行会被 updateTables 安全跳过（duplicate column name）。
ALTER TABLE agent_conversation_session ADD COLUMN total_turns INTEGER NOT NULL DEFAULT 0;
-- raw_messages_json：当前轮次产生的完整 ChatMessage 数组 JSON（含 tool_calls / tool_call_id /
-- 工具结果），即「协议执行视图」。多轮上下文恢复时原样反序列化展开，保证无损、零格式损耗。
-- 非空默认 ''（前端建轮时不写，由 Rust 在 ReAct 循环结束后回填真实 JSON）。
ALTER TABLE agent_conversation_round ADD COLUMN raw_messages_json TEXT NOT NULL DEFAULT '';

-- ---------- v12：模型表新增讯飞三件套鉴权字段（app_id / api_secret） ----------
-- 通用厂商（OpenAI 兼容）仅用 api_key；科大讯飞（iflytek）需 appId + apiKey + apiSecret 三件套，
-- 其 TTS/STT 鉴权方式为 WebSocket 动态签名（HMAC-SHA256），与标准 Bearer 不同，表单按 provider 分支渲染。
-- 存量库（建表时无该列）通过本语句补齐；重复执行会被 updateTables 安全跳过（duplicate column name）。
ALTER TABLE models ADD COLUMN app_id TEXT;
ALTER TABLE models ADD COLUMN api_secret TEXT;

-- ---------- v13：新增工程表（agent_project）与会话 project_id 绑定 ----------
-- 智能体工作空间智能绑定：用户选目录新建会话时，系统按规范化绝对路径自动建档/复用工程，
-- 会话通过 project_id 绑定到该工程（NULL 代表通用日常任务）。删除工程级联清除其下会话与轮次。
-- 1) agent_project 表（init.sql 已含 CREATE TABLE IF NOT EXISTS，此处再补一次以保证存量库在
--    仅执行 updater 的路径下也能拿到表；重复执行 CREATE TABLE IF NOT EXISTS 幂等无副作用）。
-- 2) 存量 agent_conversation_session（在 project_id 加入建表语句之前已创建）补齐该列；
--    重复执行会被 updateTables 安全跳过（duplicate column name）。
CREATE TABLE IF NOT EXISTS agent_project
(
    id             TEXT    PRIMARY KEY,
    name           TEXT    NOT NULL,
    root_path      TEXT    NOT NULL UNIQUE,
    description    TEXT,
    icon           TEXT,
    is_pinned      INTEGER NOT NULL DEFAULT 0,
    is_archived    INTEGER NOT NULL DEFAULT 0,
    custom_rules   TEXT,
    last_active_at INTEGER NOT NULL,
    created_at     INTEGER NOT NULL,
    updated_at     INTEGER NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_agent_project_root ON agent_project(root_path);
CREATE INDEX IF NOT EXISTS idx_agent_project_active ON agent_project(is_pinned DESC, last_active_at DESC);

ALTER TABLE agent_conversation_session ADD COLUMN project_id TEXT;
CREATE INDEX IF NOT EXISTS idx_agent_session_lookup ON agent_conversation_session(project_id, is_top DESC, updated_at DESC);

-- ---------- v14：对话轮次表新增规划步骤结构（plan_steps） ----------
-- 与 tool_calls_summary 对称：任务步骤（标题/状态/产物摘要）随轮次落库，
-- 历史回看时可完整重建「步骤 → 工具」嵌套视图，无需依赖运行时状态。
-- 存量库（建表时无该列）通过本语句补齐；重复执行会被 updateTables 安全跳过（duplicate column name）。
ALTER TABLE agent_conversation_round ADD COLUMN plan_steps TEXT;

-- ---------- v15：产物注册表（artifacts） ----------
-- 子任务成功闭环后登记本次任务生成的文件产物，供前端「产物画廊」浏览/打开/定位。
-- 全新表用 CREATE TABLE IF NOT EXISTS，存量库（仅有 agent_conversation_round 无 artifacts）执行本语句补齐；
-- 重复执行幂等无副作用。新装库在 init.sql 建表时即包含本表，此处再补一次保证存量库在仅走 updater 的路径下也能拿到。
CREATE TABLE IF NOT EXISTS artifacts
(
    id            TEXT    PRIMARY KEY,
    session_id    TEXT,
    round_id      TEXT,
    task_id       TEXT,
    step          INTEGER NOT NULL DEFAULT 0,
    artifact_type TEXT,
    path          TEXT    NOT NULL,
    mime_type     TEXT,
    description   TEXT,
    version       INTEGER NOT NULL DEFAULT 1,
    checksum      TEXT,
    size          INTEGER NOT NULL DEFAULT 0,
    created_at    INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_artifacts_round ON artifacts(round_id, step);
CREATE INDEX IF NOT EXISTS idx_artifacts_session ON artifacts(session_id);

-- ---------- v16：记忆宫殿表（agent_memories + agent_memory_events） ----------
-- §3.3 记忆宫殿：智能体长期可召回记忆单元 + 召回/锚定/压缩事件日志（驱动热力图与引用计数）。
-- 全新表用 CREATE TABLE IF NOT EXISTS；重复执行幂等无副作用。新装库在 init.sql 建表时即包含本表，
-- 此处再补一次保证存量库在仅走 updater 的路径下也能拿到。
CREATE TABLE IF NOT EXISTS agent_memories
(
    id            TEXT    PRIMARY KEY,
    agent_id      TEXT,
    session_id    TEXT,
    key           TEXT    NOT NULL,
    content       TEXT    NOT NULL,
    category      TEXT    NOT NULL DEFAULT 'general',
    ref_count     INTEGER NOT NULL DEFAULT 0,
    anchored      INTEGER NOT NULL DEFAULT 0,
    last_recalled INTEGER,
    created_at    INTEGER NOT NULL,
    updated_at    INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_memories_agent ON agent_memories(agent_id, category);
CREATE INDEX IF NOT EXISTS idx_memories_ref ON agent_memories(agent_id, ref_count DESC);

CREATE TABLE IF NOT EXISTS agent_memory_events
(
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    memory_id   TEXT    NOT NULL,
    event_type  TEXT    NOT NULL,
    created_at  INTEGER NOT NULL,
    CONSTRAINT fk_memory_event FOREIGN KEY(memory_id) REFERENCES agent_memories(id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS idx_memory_events_mem ON agent_memory_events(memory_id, created_at);

-- ---------- v17：小分队（Squad）协作六表 ----------
-- 一群「人」(Agent) 按协作模式（编排/流水线/群聊）处理同一事务的团队能力。
-- 全新表用 CREATE TABLE IF NOT EXISTS，重复执行幂等无副作用；
-- 新装库在 init.sql 建表时即包含本批表，此处再补一次保证存量库在仅走 updater 的路径下也能拿到。
CREATE TABLE IF NOT EXISTS agent_squad
(
    id              TEXT    PRIMARY KEY,
    name            TEXT    NOT NULL,
    logo            TEXT,
    description     TEXT,
    mode            TEXT    NOT NULL DEFAULT 'orchestrator',
    leader_agent_id TEXT,
    global_mcp_ids  TEXT,
    run_strategy    TEXT,
    created_at      INTEGER NOT NULL,
    updated_at      INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_squad_mode ON agent_squad(mode);

CREATE TABLE IF NOT EXISTS agent_squad_member
(
    id              TEXT    PRIMARY KEY,
    squad_id        TEXT    NOT NULL,
    agent_id        TEXT    NOT NULL,
    role            TEXT,
    persona_override TEXT,
    pipeline_order  INTEGER,
    is_leader       INTEGER NOT NULL DEFAULT 0,
    created_at      INTEGER NOT NULL,
    CONSTRAINT uk_squad_member UNIQUE (squad_id, agent_id),
    FOREIGN KEY(squad_id) REFERENCES agent_squad(id) ON DELETE CASCADE,
    FOREIGN KEY(agent_id) REFERENCES agent_info(id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS idx_squad_member_squad ON agent_squad_member(squad_id, pipeline_order);

CREATE TABLE IF NOT EXISTS agent_squad_chat_config
(
    squad_id          TEXT    PRIMARY KEY,
    max_rounds        INTEGER NOT NULL DEFAULT 8,
    summarizer_agent_id TEXT,
    FOREIGN KEY(squad_id) REFERENCES agent_squad(id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS agent_squad_session
(
    id          TEXT    PRIMARY KEY,
    squad_id    TEXT    NOT NULL,
    title       TEXT,
    mode        TEXT    NOT NULL,
    status      TEXT    NOT NULL DEFAULT 'RUNNING',
    snapshot    TEXT,
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL,
    FOREIGN KEY(squad_id) REFERENCES agent_squad(id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS idx_squad_session_squad ON agent_squad_session(squad_id, created_at DESC);

CREATE TABLE IF NOT EXISTS agent_squad_round
(
    id              TEXT    PRIMARY KEY,
    squad_id        TEXT    NOT NULL,
    session_id      TEXT    NOT NULL,
    speaker_agent_id TEXT,
    role            TEXT,
    content         TEXT    NOT NULL,
    kind            TEXT,
    created_at      INTEGER NOT NULL,
    FOREIGN KEY(squad_id) REFERENCES agent_squad(id) ON DELETE CASCADE,
    FOREIGN KEY(session_id) REFERENCES agent_squad_session(id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS idx_squad_round_session ON agent_squad_round(session_id, created_at);

CREATE TABLE IF NOT EXISTS agent_squad_memory
(
    id            TEXT    PRIMARY KEY,
    squad_id      TEXT    NOT NULL,
    agent_id      TEXT,
    session_id    TEXT,
    key           TEXT    NOT NULL,
    content       TEXT    NOT NULL,
    category      TEXT    NOT NULL DEFAULT 'general',
    ref_count     INTEGER NOT NULL DEFAULT 0,
    anchored      INTEGER NOT NULL DEFAULT 0,
    last_recalled INTEGER,
    created_at    INTEGER NOT NULL,
    updated_at    INTEGER NOT NULL,
    FOREIGN KEY(squad_id) REFERENCES agent_squad(id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS idx_squad_memories_squad ON agent_squad_memory(squad_id, category);
CREATE INDEX IF NOT EXISTS idx_squad_memories_ref ON agent_squad_memory(squad_id, ref_count DESC);

-- ---------- v8：小分队调度与 DAG 编排字段 ----------
-- 定时模式上次触发时刻（防分钟内重复触发）；存量库（建表时无该列）通过本语句补齐，
-- 重复执行会被 updateTables 安全跳过（duplicate column name）。
ALTER TABLE agent_squad ADD COLUMN last_scheduled_at INTEGER;
-- 流水线 DAG 依赖（JSON 数组，存上游成员 agent_id；空=按 pipeline_order 线性）；
-- 存量库（建表时无该列）通过本语句补齐；重复执行会被安全跳过。
ALTER TABLE agent_squad_member ADD COLUMN depends_on TEXT;

-- ---------- v18：小分队唯一标识（unique_id） ----------
-- 供外部系统按唯一标识触发 / 引用小分队（API 触发既可用内部 id，也可用 unique_id）。
-- 存量库（建表时无该列）通过本语句补齐；重复执行会被 updateTables 安全跳过（duplicate column name）。
ALTER TABLE agent_squad ADD COLUMN unique_id TEXT;

-- ---------- v19：小分队「是否支持文件输入」开关 ----------
-- 控制运行该小分队时是否允许附带文件输入（如流水线的起始输入节点可挂载文件）。
-- 存量库（建表时无该列）通过本语句补齐；重复执行会被 updateTables 安全跳过（duplicate column name）。
ALTER TABLE agent_squad ADD COLUMN supports_file_input INTEGER NOT NULL DEFAULT 0;

-- ---------- v20：小分队「工作目录」 ----------
-- 用户自选的产物输出根目录（绝对路径）；为空则运行期回退默认隔离目录
-- `.wd_mem/squads/{squad_id}/`。成员实际工作区为 {workspace_dir}/{agent_id}（保留相互隔离）。
-- 存量库（建表时无该列）通过本语句补齐；重复执行会被 updateTables 安全跳过（duplicate column name）。
ALTER TABLE agent_squad ADD COLUMN workspace_dir TEXT;

-- ---------- v21：小分队「全局 MCP 工具级开关」 ----------
-- 记录各 MCP 服务下被禁用的工具 id（JSON 对象：{ [mcpId]: string[] }），
-- 与 global_mcp_ids（启用的服务列表）配合实现「按服务总开关 + 按工具子开关」。
-- 存量库（建表时无该列）通过本语句补齐；重复执行会被 updateTables 安全跳过（duplicate column name）。
ALTER TABLE agent_squad ADD COLUMN global_mcp_tools TEXT;

-- ---------- v22：智能体表新增「计划审批策略模式」开关字段 ----------
-- 对应 init.sql 已建表即含该列；存量库（在 plan_auto_approve_mode 加入建表语句之前已创建）实际表结构缺少该列，
-- 新建/更新智能体时 INSERT 含 plan_auto_approve_mode 会报 "table agent_info has no column named plan_auto_approve_mode"。
-- 存量库通过本语句补齐；重复执行会被 updateTables 安全跳过（duplicate column name）。
-- 取值：always=每次复合任务都走人工审批 / sensitive=仅含敏感操作的计划才审批（纯低风险任务自动放行）/ never=从不审批。默认 always。
ALTER TABLE agent_info ADD COLUMN plan_auto_approve_mode TEXT NOT NULL DEFAULT 'always';

-- ---------- v23：自定义脚本插件三表（user_plugin_tool / agent_plugin_ref / plugin_run_log） ----------
-- 本地可执行函数（FaaS）模块后端存储。全新表用 CREATE TABLE IF NOT EXISTS，重复执行幂等无副作用；
-- 新装库在 init.sql 建表时即包含本批表，此处再补一次保证存量库在仅走 updater 的路径下也能拿到。
CREATE TABLE IF NOT EXISTS user_plugin_tool
(
    id                TEXT    PRIMARY KEY,
    name              TEXT    NOT NULL,
    identifier        TEXT    NOT NULL,
    description       TEXT    NOT NULL,
    runtime           TEXT    NOT NULL,
    script_content    TEXT    NOT NULL,
    parameters_schema TEXT    NOT NULL,
    dependencies      TEXT,
    sample_params     TEXT,
    enabled           INTEGER NOT NULL DEFAULT 1,
    timeout_sec       INTEGER NOT NULL DEFAULT 60,
    scenario          TEXT,
    last_run_at       INTEGER,
    last_run_status   INTEGER,
    created_at        INTEGER NOT NULL,
    updated_at        INTEGER NOT NULL,
    CONSTRAINT uk_user_plugin_identifier UNIQUE (identifier)
);

CREATE TABLE IF NOT EXISTS agent_plugin_ref
(
    id         TEXT    PRIMARY KEY,
    agent_id   TEXT    NOT NULL,
    plugin_id  TEXT    NOT NULL,
    is_active  INTEGER NOT NULL DEFAULT 1,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    CONSTRAINT uk_agent_plugin UNIQUE (agent_id, plugin_id)
);
CREATE INDEX IF NOT EXISTS idx_agent_plugin_agent ON agent_plugin_ref (agent_id);

CREATE TABLE IF NOT EXISTS plugin_run_log
(
    id             TEXT    PRIMARY KEY,
    plugin_id      TEXT    NOT NULL,
    agent_id       TEXT,
    session_id     TEXT,
    source         TEXT    NOT NULL,
    params         TEXT,
    ok             INTEGER NOT NULL,
    exit_code      INTEGER,
    duration_ms    INTEGER,
    stdout         TEXT,
    stderr         TEXT,
    error_type     TEXT,
    missing_package TEXT,
    created_at     INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_plugin_run_log_plugin ON plugin_run_log (plugin_id, created_at DESC);

-- ============================================================
-- ---------- v24：agent_info 新增 appearance（Pixel Agent 形象设计配置 JSON） ----------
-- 形象设计弹窗的再编辑源：保存形象时生成 PNG dataURL 写 logo（展示源），结构化配置写本列。
-- NULL = 从未使用形象设计生成过（或仅历史上传头像）。
ALTER TABLE agent_info ADD COLUMN appearance TEXT;
-- ---------- v25：app_config 新增 vector_path（LanceDB 向量库数据根目录） ----------
-- 记忆 / artifacts / 知识库切块向量统一存 LanceDB（默认 $APPDATA/.vectors）；
-- SQLite 只存业务元数据，不存 embedding（设计稿 v2.0 §3.1）。INSERT OR IGNORE 幂等，存量库补默认值。
INSERT OR IGNORE INTO app_config (key, value) VALUES ('vector_path', '$APPDATA/.vectors');

-- ============================================================
-- ---------- v26：agent_conversation_round 新增 segments_json（交错时间线持久化） ----------
-- 思考旁白 / 工具调用 / 正文按真实时序穿插的时间线 JSON（ChatSegment[]）；
-- 刷新 / 历史加载时据此重建穿插渲染；旧 round NULL = 回退旧渲染。
ALTER TABLE agent_conversation_round ADD COLUMN segments_json TEXT;

-- ============================================================
-- ---------- v27：记忆蒸馏候选表（M3 #20260918007） ----------
-- 会话压缩蒸馏的「值得升入长期记忆」候选 pending 区；active 模式等用户确认，
-- forced 模式不落此表（引擎直接自动转入）。新装库 init.sql 已含该表。
CREATE TABLE IF NOT EXISTS agent_memory_candidates
(
    id         TEXT    PRIMARY KEY,
    agent_id   TEXT,
    session_id TEXT,
    key        TEXT    NOT NULL,
    content    TEXT    NOT NULL,
    category   TEXT    NOT NULL DEFAULT 'other',
    source     TEXT    NOT NULL DEFAULT 'distill',
    status     TEXT    NOT NULL DEFAULT 'pending',
    created_at INTEGER NOT NULL,
    decided_at INTEGER
);
CREATE INDEX IF NOT EXISTS idx_mem_candidates_agent ON agent_memory_candidates(agent_id, status);

-- ============================================================
-- ---------- v28：知识库 RAG 索引（K1 第二期重设计，设计稿 docs/knowledge-rag-design.md） ----------
-- 资产级索引状态与增量判据；chunk 正文与向量权威在 LanceDB kb_chunks（SQLite 不存 embedding）。
-- digest=文件内容 hash（增量索引判据，NULL=未索引）；indexed_at=最近成功索引时间；
-- meta_data=资产级 JSON（标签云 tags 等业务元数据）。
ALTER TABLE knowledge_asset ADD COLUMN digest TEXT;
ALTER TABLE knowledge_asset ADD COLUMN indexed_at INTEGER;
ALTER TABLE knowledge_asset ADD COLUMN meta_data TEXT;
-- 嵌入维度表级记录（LanceDB 向量列建表即固定）；空串=尚未索引过，首次成功索引时回填实际维度。
INSERT OR IGNORE INTO app_config (key, value) VALUES ('kb_embed_dim', '');

-- ============================================================
-- ---------- v29：智能体 × 知识库关联表（K2） ----------
-- 绑定关系决定 native__kb_search 的检索范围与工具注册与否（未绑定不注册）。新装库 init.sql 已含该表。
CREATE TABLE IF NOT EXISTS agent_kb_ref
(
    id         TEXT    PRIMARY KEY,
    agent_id   TEXT    NOT NULL,
    kb_id      TEXT    NOT NULL,
    is_active  INTEGER NOT NULL DEFAULT 1,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    CONSTRAINT uk_agent_kb UNIQUE (agent_id, kb_id)
);

-- ============================================================
-- ---------- v30：服务器托管（Host）管理面（设计稿 docs/server-hosting-design.md） ----------
-- 独立授权域（domain=host），与本地审批硬隔离；Agent 只见 server_id，凭证永不入授权链。
-- 六表：server_host / server_credential / agent_server_ref / server_exec_log / host_grant / host_authz_log。
CREATE TABLE IF NOT EXISTS server_host
(
    id                  TEXT    PRIMARY KEY,
    name                TEXT    NOT NULL,
    host                TEXT    NOT NULL,
    port                INTEGER NOT NULL DEFAULT 22,
    user                TEXT    NOT NULL,
    auth_type           TEXT    NOT NULL DEFAULT 'password',
    credential_id       TEXT,
    path_allow          TEXT,
    path_deny           TEXT,
    local_path_allow    TEXT,
    default_cwd         TEXT,
    login_note          TEXT,
    sudo_mode           TEXT    NOT NULL DEFAULT 'none',
    sudo_user           TEXT    NOT NULL DEFAULT 'root',
    host_auto_mode      TEXT    NOT NULL DEFAULT 'strict',
    allow_grant_memory  INTEGER NOT NULL DEFAULT 0,
    l3_policy           TEXT    NOT NULL DEFAULT 'single_shot',
    grant_bind_as_user  INTEGER NOT NULL DEFAULT 1,
    tags                TEXT,
    note                TEXT,
    last_used_at        INTEGER,
    created_at          INTEGER NOT NULL,
    updated_at          INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_server_host_updated ON server_host (updated_at DESC);

CREATE TABLE IF NOT EXISTS server_credential
(
    id          TEXT    PRIMARY KEY,
    secret_type TEXT    NOT NULL,
    secret_enc  TEXT    NOT NULL,
    hint        TEXT    NOT NULL,
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS agent_server_ref
(
    id           TEXT    PRIMARY KEY,
    agent_id     TEXT    NOT NULL,
    server_id    TEXT    NOT NULL,
    role         TEXT    NOT NULL DEFAULT 'secondary',
    cwd_override TEXT,
    created_at   INTEGER NOT NULL,
    updated_at   INTEGER NOT NULL,
    CONSTRAINT uk_agent_server UNIQUE (agent_id, server_id)
);
CREATE INDEX IF NOT EXISTS idx_agent_server_agent ON agent_server_ref (agent_id);

CREATE TABLE IF NOT EXISTS server_exec_log
(
    id          TEXT    PRIMARY KEY,
    server_id   TEXT    NOT NULL,
    agent_id    TEXT,
    session_id  TEXT,
    run_id      TEXT,
    tool_name   TEXT    NOT NULL,
    argv        TEXT,
    as_user     TEXT,
    cwd         TEXT,
    started_at  INTEGER NOT NULL,
    duration_ms INTEGER,
    exit_code   INTEGER,
    bytes_in    INTEGER,
    bytes_out   INTEGER,
    approved    TEXT,
    error       TEXT,
    created_at  INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_server_exec_log_server ON server_exec_log (server_id, created_at DESC);

CREATE TABLE IF NOT EXISTS host_grant
(
    grant_id     TEXT    PRIMARY KEY,
    domain       TEXT    NOT NULL DEFAULT 'host',
    run_id       TEXT    NOT NULL,
    agent_id     TEXT    NOT NULL,
    server_id    TEXT    NOT NULL,
    action       TEXT    NOT NULL,
    as_user      TEXT    NOT NULL,
    risk_key     TEXT    NOT NULL,
    scope_digest TEXT,
    granted_by   TEXT    NOT NULL,
    granted_at   INTEGER NOT NULL,
    expires_at   INTEGER NOT NULL,
    max_uses     INTEGER NOT NULL DEFAULT 1,
    uses         INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_host_grant_lookup ON host_grant (run_id, agent_id, server_id, action, as_user, risk_key);

CREATE TABLE IF NOT EXISTS host_authz_log
(
    id             TEXT    PRIMARY KEY,
    run_id         TEXT,
    session_id     TEXT,
    agent_id       TEXT,
    server_id      TEXT,
    action         TEXT,
    as_user        TEXT,
    risk_level     TEXT,
    risk_key       TEXT,
    signals_json   TEXT,
    decision       TEXT,
    grant_id       TEXT,
    request_digest TEXT,
    created_at     INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_host_authz_log_server ON host_authz_log (server_id, created_at DESC);

-- ---------- v31：TOFU 主机键指纹（服务器托管，台账 P0-1） ----------
-- 首次连接记录服务器 SSH 主机键指纹（SHA-256/base64-nopad，russh_keys::PublicKey::fingerprint）；
-- 后续连接比对：一致放行、不一致拒绝（中间人/服务器重装换键告警）。重置=置 NULL，下次连接重新记录。
ALTER TABLE server_host ADD COLUMN known_key_fingerprint TEXT;


-- ---------- v32：run 轨迹持久化（台账 D4） ----------
CREATE TABLE IF NOT EXISTS agent_run_trace
(
    run_id            TEXT    PRIMARY KEY,
    agent_id          TEXT,
    session_id        TEXT,
    started_at        INTEGER,
    finished_at       INTEGER NOT NULL,
    events_json       TEXT    NOT NULL,
    thinking          TEXT,
    reply             TEXT,
    prompt_tokens     INTEGER,
    completion_tokens INTEGER,
    created_at        INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_agent_run_trace_session ON agent_run_trace (session_id, started_at DESC);
CREATE INDEX IF NOT EXISTS idx_agent_run_trace_agent ON agent_run_trace (agent_id, started_at DESC);

-- ---------- v33：小分队 S1 交接与并行（设计方案 v1.4 §4.4/§4.5/§5） ----------
-- L2 状态板快照列（单写者=调度协程；成员不直接 UPDATE session 行）。
ALTER TABLE agent_squad_session ADD COLUMN board_json TEXT;
-- 交接箱登记：HandoffBundle 唯一 source of truth（§5 单源约定）。
CREATE TABLE IF NOT EXISTS agent_squad_handoff
(
    id            TEXT    PRIMARY KEY,
    squad_id      TEXT    NOT NULL,
    session_id    TEXT    NOT NULL,
    task_id       TEXT    NOT NULL,
    from_agent_id TEXT    NOT NULL,
    status        TEXT    NOT NULL,
    bundle_json   TEXT    NOT NULL,
    created_at    INTEGER NOT NULL,
    FOREIGN KEY(session_id) REFERENCES agent_squad_session(id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS idx_squad_handoff_session ON agent_squad_handoff(session_id, created_at);

-- ---------- v34：小分队 S1 批次2——Contract 落库 + 群聊决策卡（设计方案 v1.4 §4.3/§4.4.5） ----------
ALTER TABLE agent_squad_session ADD COLUMN contract_json TEXT;   -- Mission Contract：任务分工/依赖/期望产物快照
-- 黑板决策卡（L2）：群聊共识 / 关键决定结构化落下，供后续生产波继承（§4.4.5）。
CREATE TABLE IF NOT EXISTS agent_squad_decision
(
    id         TEXT    PRIMARY KEY,
    squad_id   TEXT    NOT NULL,
    session_id TEXT    NOT NULL,
    kind       TEXT    NOT NULL,              -- plan | risk | scope | handoff
    content    TEXT    NOT NULL,
    created_at INTEGER NOT NULL,
    FOREIGN KEY(session_id) REFERENCES agent_squad_session(id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS idx_squad_decision_session ON agent_squad_decision(session_id, created_at);

-- ---------- v35：小分队 S2 可验证——Delivery Pack 落库（设计方案 v1.4 §4.8） ----------
ALTER TABLE agent_squad_session ADD COLUMN pack_json TEXT;   -- Delivery Pack 快照（证据链+成本+产物索引）

-- ---------- v36：小分队 S2 批次2——打断说话信箱（设计方案 v1.4 §4.11/§5） ----------
-- 插话审计唯一事实源：运行中打断（Live inject）/ 等待中搭话（pre_talk）统一落表；
-- task_id = 编排式任务 id / 流水线节点 id / 群聊成员 agent_id；status: queued → delivered | dropped。
CREATE TABLE IF NOT EXISTS agent_squad_inject
(
    id           TEXT    PRIMARY KEY,
    squad_id     TEXT    NOT NULL,
    session_id   TEXT    NOT NULL,
    task_id      TEXT    NOT NULL,
    run_id       TEXT,
    source       TEXT    NOT NULL,           -- user | leader | system
    mode         TEXT    NOT NULL,           -- soft | hard | pre_talk
    content      TEXT    NOT NULL,
    status       TEXT    NOT NULL,           -- queued | delivered | dropped
    created_at   INTEGER NOT NULL,
    delivered_at INTEGER,
    FOREIGN KEY(session_id) REFERENCES agent_squad_session(id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS idx_squad_inject_session ON agent_squad_inject(session_id, created_at);

-- ---------- v37：小分队 S2 收尾——角色工具面（设计方案 v1.4 §4.2） ----------
-- 成员工具面（能力层裁剪，非 prompt）：{mode: inherit|allowlist|denylist, nativeTools:[], mcpTools:[], skillIds:[]}。
-- 裁剪发生在成员规划之前——planner_digest 从 registry 派生（S6），能力大纲与实际工具自动同源。
ALTER TABLE agent_squad_member ADD COLUMN tool_profile_json TEXT;

-- ---------- v38：小分队 S3 批次2——chat_then_execute 结论转执行（设计方案 v1.4 §7.1） ----------
-- 群聊汇总产出行动项后自动转 Wave 续跑（行动项 → 委派任务，复用编排式波次循环）。
-- 0=关（默认，维持纯讨论收口）；1=开。
ALTER TABLE agent_squad_chat_config ADD COLUMN execute_actions INTEGER NOT NULL DEFAULT 0;

-- ---------- v39：MCP 内建 Server 信任协议（F001）——配对设备表 ----------
-- token 只存 SHA-256 哈希；明文仅在 /pair 配对成功时一次性返回给设备。
CREATE TABLE IF NOT EXISTS mcp_paired_device
(
    id           TEXT    PRIMARY KEY,
    name         TEXT    NOT NULL,
    token_hash   TEXT    NOT NULL UNIQUE,
    fingerprint  TEXT    NOT NULL,
    created_at   INTEGER NOT NULL,
    last_seen    INTEGER NOT NULL
);

-- ---------- v40：持久目录 fs scope 授权凭据（F003 follow-up） ----------
-- path 本身不可信（渲染层可经 plugin-sql 改写业务表路径字段），跨重启恢复 scope 以
-- HMAC-SHA256(scope_key || path) 签名为准，密钥存 OS 凭据管理器、不经 IPC 暴露。
-- scope_key：config:<数据目录键> | project:<工程 id> | squad:<小分队 id>；
-- 签发仅经 Rust record_fs_scope_grant（先校验 fs_scope 来源），本表对渲染层只读无效。
CREATE TABLE IF NOT EXISTS fs_scope_grant
(
    scope_key  TEXT    PRIMARY KEY,
    path       TEXT    NOT NULL,
    mac        TEXT    NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

-- ---------- v41：小分会话归属进程 PID（F011） ----------
-- 启动清扫只收敛「无主」半终态会话（owner_pid 为空 / 异 PID / 本进程但无存活协程登记），
-- 本进程活跃会话绝不清扫（SQUAD_CANCELS 为真相源），防清扫误杀在跑协作。
ALTER TABLE agent_squad_session ADD COLUMN owner_pid INTEGER;

-- ---------- v42：AgentStudio 升级 M0——运行实体与资产快照 ----------
-- 背景见 .workspace/.future/AgentStudio升级/AgentStudio升级方案-v1.md §3 支柱一。
-- 旧实现只有"终态才归档"的事件流（agent_run_trace），没有"一次运行"的身份：
-- 卡在审批 / 崩溃 / 被强杀的运行库里零记录，运行状态无处挂账。
-- 本表建的是身份与状态机（起播即插行，全程 UPDATE），trace 表仍是事件流归档。
CREATE TABLE IF NOT EXISTS agent_run
(
    run_id            TEXT    PRIMARY KEY,
    agent_id          TEXT    NOT NULL,
    agent_name        TEXT,
    session_id        TEXT,
    round_id          TEXT,
    workspace         TEXT,
    llm_model         TEXT,
    status            TEXT    NOT NULL,
    ended_reason      TEXT,
    error             TEXT,
    started_at        INTEGER NOT NULL,
    finished_at       INTEGER,
    prompt_tokens     INTEGER NOT NULL DEFAULT 0,
    completion_tokens INTEGER NOT NULL DEFAULT 0,
    trace_persisted   INTEGER NOT NULL DEFAULT 0,
    owner_pid         INTEGER,
    created_at        INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_agent_run_agent ON agent_run (agent_id, started_at DESC);
CREATE INDEX IF NOT EXISTS idx_agent_run_session ON agent_run (session_id, started_at DESC);
CREATE INDEX IF NOT EXISTS idx_agent_run_status ON agent_run (status, started_at DESC);

-- 运行时资产快照：钉住"这次用了哪些能力"，为 M2 角色版本化提供挂靠点。
CREATE TABLE IF NOT EXISTS agent_run_asset_pin
(
    run_id   TEXT    NOT NULL,
    kind     TEXT    NOT NULL,
    ref_id   TEXT    NOT NULL,
    ref_name TEXT,
    digest   TEXT,
    PRIMARY KEY (run_id, kind, ref_id)
);
CREATE INDEX IF NOT EXISTS idx_agent_run_asset_pin_ref ON agent_run_asset_pin (kind, ref_id);

-- ---------- v43：AgentStudio 升级 M1-2——运行模式 ----------
-- 判据主输入：见 init.sql 的 agent_info.run_mode 注释与
-- .workspace/.future/AgentStudio升级/AgentStudio升级方案-v1.md §3 支柱二。
-- 注意：本段两条语句实际挪到文末 v44，原因见 v44 说明。
-- 默认 controlled（受控执行）= 首次使用落在"工作区内写不打断、越界要点头"这一档。
-- 存量库沿用旧 auto_tool_exec_mode 的语义回填：1=自动执行 → workspace_auto，
-- 0 → controlled。这样升级前后对"写文件要不要弹审批"的行为不会突变。

-- ---------- v44：补做 v43 的 ALTER ----------
-- 为什么多出一版：v43 那次我把 init.sql 的 SCHEMA_VERSION 与 updater.sql 的语句
-- 分两次保存。第一次保存触发前端整页重载，updateTables 看到 target=43、库=42，
-- 于是重放当时还没有 v43 语句的 updater.sql 并封版 43；第二次保存才写进 ALTER，
-- 但此时 current 已等于 target，直接早退，ALTER 永远不会再执行。
-- 后果：库里 user_version=43 而 agent_info 没有 run_mode 列，角色保存语句报
-- no such column。这是封版机制的真实缺口：版本号封的是「跑过 updater.sql」，
-- 不是「这份内容的 updater.sql 跑过」。缺口本身记入升级方案文档待治。
-- 两条语句都幂等：新库从 init.sql 已有该列，此处走 duplicate column 安全跳过。
ALTER TABLE agent_info ADD COLUMN run_mode TEXT NOT NULL DEFAULT 'controlled';
UPDATE agent_info SET run_mode = 'workspace_auto' WHERE auto_tool_exec_mode = 1;

-- ---------- v45：删除死列 server_host.allow_grant_memory ----------
-- 该列对应的 UI 开关写着「本任务内记住（L1 免弹）」，但全链路没有任何分支读它：
-- DB -> HostBinding -> HostApprovalMeta -> 前端 hostMeta 类型，一路只是搬运。
-- 承诺了一个不存在的行为，比死代码更该清。代码侧引用已在 986aec1 撤掉。
-- 前置核查：SQLite 3.50.4 支持 DROP COLUMN（3.35+）；该列上无索引、无触发器、无视图，
-- server_host 仅有的索引是主键 autoindex 与 idx_server_host_updated(updated_at)。
-- 幂等靠 SqlService 新增的「语句是 DROP COLUMN 且报 no such column 则安全跳过」分支：
-- 封版键含 updater.sql 内容指纹，以后任何人再改这份文件都会让整份重放一次，届时列已不在。
ALTER TABLE server_host DROP COLUMN allow_grant_memory;

-- ---------- v46：AgentStudio 升级 M2——定义层三件（角色版本 / 角色挂工程 / 运行归属工程） ----------
-- 建表语句与 init.sql v46 段同形（ddl-contract.test.ts 会比对两份建出的表是否一致）。
-- 存量库只多一个 agent_run.project_id 列，历史行留 NULL＝"升级前那轮没有工程归属"，
-- 不回填：workspace 是当时的真值，猜一个 project_id 反而把台账写脏。
ALTER TABLE agent_run ADD COLUMN project_id TEXT;

CREATE TABLE IF NOT EXISTS agent_definition_revision
(
    id         TEXT    PRIMARY KEY,
    agent_id   TEXT    NOT NULL,
    revision   INTEGER NOT NULL,
    definition TEXT    NOT NULL,
    digest     TEXT    NOT NULL,
    source     TEXT    NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    CONSTRAINT uk_agent_definition_revision UNIQUE (agent_id, revision)
);

CREATE TABLE IF NOT EXISTS agent_project_ref
(
    id         TEXT    PRIMARY KEY,
    agent_id   TEXT    NOT NULL,
    project_id TEXT    NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    CONSTRAINT uk_agent_project UNIQUE (agent_id, project_id)
);
CREATE INDEX IF NOT EXISTS idx_agent_project_ref_project ON agent_project_ref (project_id, agent_id);

-- ---------- v47：AgentStudio 升级 T2——活体回路 ----------
-- 列与表都与 init.sql v47 段同形（ddl-contract.test.ts 按列名集合比对，不看位置：
-- ALTER 加列只能落末尾，而所有 SQL 都按列名取，位置不是契约）。
-- 不回填任何数据：老工程 health_checks 为 NULL = 从未声明，引擎一条都不跑。
ALTER TABLE agent_project ADD COLUMN health_checks TEXT;

CREATE TABLE IF NOT EXISTS agent_run_health
(
    run_id        TEXT    NOT NULL,
    seq           INTEGER NOT NULL,
    kind          TEXT    NOT NULL,
    name          TEXT,
    command       TEXT    NOT NULL,
    cwd           TEXT,
    exit_code     INTEGER,
    timed_out     INTEGER NOT NULL DEFAULT 0,
    duration_ms   INTEGER,
    passed        INTEGER NOT NULL,
    failures_json TEXT,
    summary       TEXT,
    created_at    INTEGER NOT NULL,
    PRIMARY KEY (run_id, seq)
);

-- ---------- v48：AgentStudio 升级 T3——快照与运行的绑定 ----------
-- 只加列，不动任何既有语义。三条 ALTER 都幂等（新库从 init.sql 已有，走 duplicate column 跳过）。
-- 不回填历史运行：老运行的快照即便目录还在，也无法证明"哪份对应哪次"，
-- 填错时间戳的回退比"没有回退"危险得多。
ALTER TABLE agent_run ADD COLUMN snapshot_stamp TEXT;
ALTER TABLE agent_run ADD COLUMN snapshot_files INTEGER;
ALTER TABLE agent_run ADD COLUMN snapshot_bytes INTEGER;

-- ---------- v49：AgentStudio 升级 T3-b——逐块改动台账 ----------
-- 表定义与 init.sql v49 段同形（ddl-contract.test.ts 按列名集合比对，不看位置）。
-- 不回填任何数据：v49 之前的运行没有留过「改动前内容」，凭事后补出来的 diff
-- 只能告诉用户"大概改了这些"，而撤销会照着它真的写文件——猜出来的补丁不能落盘。
CREATE TABLE IF NOT EXISTS agent_run_change
(
    run_id      TEXT    NOT NULL,
    seq         INTEGER NOT NULL,
    tool        TEXT    NOT NULL,
    path        TEXT    NOT NULL,
    op          TEXT,
    added       INTEGER,
    removed     INTEGER,
    hunks_json  TEXT,
    reverted    INTEGER NOT NULL DEFAULT 0,
    created_at  INTEGER NOT NULL,
    PRIMARY KEY (run_id, seq)
);

-- ---------- v50：AgentStudio 升级 T5-b——运行中追加引导的审计 ----------
-- 表定义与 init.sql v50 段同形（ddl-contract.test.ts 按列名集合比对，不看位置）。
-- 不回填任何数据：v50 之前的运行没有插话信箱（单 Agent 路径当时硬传 None），
-- 凭空补一行"已送达"就是把没发生过的事写进审计。
CREATE TABLE IF NOT EXISTS agent_run_inject
(
    id           TEXT    PRIMARY KEY,
    run_id       TEXT    NOT NULL,
    agent_id     TEXT    NOT NULL,
    session_id   TEXT,
    source       TEXT    NOT NULL,
    content      TEXT    NOT NULL,
    status       TEXT    NOT NULL,
    created_at   INTEGER NOT NULL,
    delivered_at INTEGER
);
CREATE INDEX IF NOT EXISTS idx_run_inject_run ON agent_run_inject(run_id, created_at);

-- ---------- v51：AgentStudio 升级 T5-c——断点续跑 + 两套收割器同纪律 ----------
-- 两条 ALTER，列都与 init.sql v51 段同形（ddl-contract.test.ts 按列名集合比对，不看位置）。
--
-- ① agent_run.resumed_from：续跑算**新一次运行**（方案附录 E.4 #1 已采纳）。
--    把两次中断并到一行会让 token、耗时、改动台账、快照全部串台，运行记录页也就
--    答不出"这次比上次多干了什么"。NULL = 不是续跑来的。
--    不回填：v51 之前没有续跑入口（agent_resume 是本批新增），指一个来源就是造假。
-- ② agent_conversation_round.owner_pid：统一两套收割器的判据。
--    轮次收割 sweep_orphan_rounds 此前不看归属，无条件给所有 end_time IS NULL 的行盖
--    时刻；而 agent_run 的收割按 owner_pid 判无主。两个答案并存时的真症状：运行途中
--    调一次 MCP 的 agent_sweep_orphan_rounds，正在跑的那一轮就被收尾成已结束。
--    存量行留 NULL = 归属未知，按无主处理（与 agent_run.owner_pid IS NULL 同一口径）。
ALTER TABLE agent_run ADD COLUMN resumed_from TEXT;
ALTER TABLE agent_conversation_round ADD COLUMN owner_pid INTEGER;

-- v51 的续跑来源索引（与 init.sql 同形）。新库建表时已带，存量库靠这一条补齐。
CREATE INDEX IF NOT EXISTS idx_agent_run_resumed ON agent_run (resumed_from, started_at DESC);

-- ---------- v52：T8 移除小分队（用户 2026-12-04 明令直删："直接删除，我不要了，我确定"） ----------
-- 代码侧 agent/squad/ 模块、MCP squad_* 14 工具、工作台入口已同步删除（同批提交）。
-- 数据安全网：整库备份 workduo.db.bak-20261204-B04（含 WAL）+ 逐表导出
-- %APPDATA%/com.workduo.dev/b04-squad-export.sql（9 表 585 行，删除前快照）。
-- DROP 顺序按外键依赖：成员/配置/会话子表先于 squad 主表。
DROP TABLE IF EXISTS agent_squad_member;
DROP TABLE IF EXISTS agent_squad_chat_config;
DROP TABLE IF EXISTS agent_squad_round;
DROP TABLE IF EXISTS agent_squad_memory;
DROP TABLE IF EXISTS agent_squad_handoff;
DROP TABLE IF EXISTS agent_squad_decision;
DROP TABLE IF EXISTS agent_squad_inject;
DROP TABLE IF EXISTS agent_squad_session;
DROP TABLE IF EXISTS agent_squad;
DROP INDEX IF EXISTS idx_squad_mode;
DROP INDEX IF EXISTS idx_squad_member_squad;
DROP INDEX IF EXISTS idx_squad_session_squad;
DROP INDEX IF EXISTS idx_squad_round_session;
DROP INDEX IF EXISTS idx_squad_handoff_session;
DROP INDEX IF EXISTS idx_squad_decision_session;
DROP INDEX IF EXISTS idx_squad_inject_session;
DROP INDEX IF EXISTS idx_squad_memories_squad;
DROP INDEX IF EXISTS idx_squad_memories_ref;

-- ---------- v53：模型新增接口协议字段（API 直连改造 B08） ----------
ALTER TABLE models ADD COLUMN api_protocol TEXT NOT NULL DEFAULT 'openai';

-- ---------- v54：智能体新增运行时形态与 CLI 配置列（CLI 智能体接入 B18-A） ----------
-- 同表两形态（方案 §2 红线 1）：CLI 智能体是 agent_info 的一行，不是新实体，
-- 列表 / 对话入口 / 删除 / agent_conversation_session|round 全部自然复用。
-- runtime_kind 必须带 NOT NULL DEFAULT 'llm'：存量角色迁移后要读到 'llm' 而不是空串——
-- 空串会让读侧 RuntimeKind::parse 无法区分「老库没这列」与「明确配了空值」，
-- config_loader 那句 warn 点名就无从谈起（与 v53 的 api_protocol 同款理由）。
-- 不建 runtime_kind 索引：CLI 条目量级是个位数角色；且依赖新列的索引若留在 init.sql，
-- 存量库重放会报 no such column 并卡死整个迁移（见 ddl-contract 的「升级路径闸门」用例）。
ALTER TABLE agent_info ADD COLUMN runtime_kind TEXT NOT NULL DEFAULT 'llm';
-- 可空：LLM 形态恒为 NULL。CLI 明细（entryId/command/args/env/lastHandshake…）
-- 收进这一个 JSON 列，免得每加一个握手字段就动一次 DDL。
ALTER TABLE agent_info ADD COLUMN cli_config TEXT;

