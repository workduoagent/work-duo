//! 阶段二：任务拆解规划链（DAG Planner）。
//!
//! 大模型在此阶段只扮演「系统架构师」：出蓝图，不碰代码。
//! 提示中**不注入具体工具的 JSON Schema**（节约数千 Token），只注入高度概括的能力大纲，
//! 防止模型意淫出系统不具备的能力（如调用宿主 shell）。
//!
//! 容错铁律：规划 JSON 解析失败时**绝不让流水线崩溃**——降级为 Single-Task Fallback，
//! 把用户原始输入封装为唯一原子任务，直接下发阶段三。

use serde_json::json;
use serde_json::Value;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use crate::agent::engine::runtime;
use crate::agent::engine::tools::ToolRegistry;
use crate::agent::types::AgentRuntimeConfig;
use crate::agent::types::PlanDAG;
use crate::agent::types::PlanSubTask;

/// 规划步数上限：超出截断（防止模型拆出十几步导致流水线冗长、Token 失控）。
const MAX_PLAN_STEPS: usize = 5;

/// 生成任务规划。返回 (PlanDAG, 本次规划的真实 token 用量)。
///
/// `session_background`：会话背景摘要（滚动摘要 + 最近用户原话，来自 load_session_background）。
/// 2026-09-26 指代断链修复：规划器此前只看得到当前一句话——「搜索**这个国家**的详细信息」
/// 被规划成「请用户补充国家名称」的废步骤（实测把子任务带偏成重新要图）。注入背景后
/// 规划器能解析指代、直接规划正确的检索步骤。
#[tracing::instrument(skip_all)]
pub async fn build_plan(
    cfg: &AgentRuntimeConfig,
    prompt: &str,
    workspace: Option<&str>,
    cancel: Option<&Arc<AtomicBool>>,
    registry: &ToolRegistry,
    session_background: Option<&str>,
) -> (PlanDAG, (u64, u64), String) {
    let outline = capability_outline(registry, cfg);
    let ws_line = workspace
        .map(|w| format!("\n当前工作空间目录：{w}（所有文件产物都必须落在该目录内）"))
        .unwrap_or_default();
    // JSON 输出示例（独立普通字符串，避免 format! 内花括号转义负担）。
    let json_example = "{\"goal_summary\":\"一句话目标\",\"tasks\":[{\"step\":1,\"task_id\":\"t1\",\"title\":\"短标题\",\"description\":\"这一步具体做什么、产出什么文件或结果\",\"success_criteria\":[{\"type\":\"file_nonempty\",\"target\":\"output/data.csv\"}],\"depends_on\":[]},{\"step\":2,\"task_id\":\"t2\",\"title\":\"运行校验脚本验证\",\"description\":\"读取 t1 的 data.csv 跑校验脚本，确认数据处理正确（进程退出码 0 即成功）\",\"success_criteria\":[{\"type\":\"command_succeeded\"}],\"depends_on\":[\"t1\"]}]}";
    let sys = format!(
        "你是一名任务规划架构师。把用户的宏观目标拆解为可顺序执行的原子步骤。\
\n\n当前系统具备以下原子能力：\
\n{0}\
\n{1}\
\n\n拆解规则：\
\n1. 每个步骤必须能用上述能力独立完成，严禁编造不存在的能力（如调用宿主 shell、直接控制外部桌面应用）；\
\n2. 步骤按执行顺序排列，前一步的产出供后一步使用；\
\n3. 步骤数量控制在 1~{MAX_PLAN_STEPS} 个，能少不多——简单目标只拆 1~2 步；**同时单步骤体量要小**：一个步骤产出/修改的文件数建议不超过 5 个，超过就按模块/层次拆成多步（如「初始化工程骨架」「实现核心模块」「编写测试套件」）——单步过大时执行器会在工具轮预算内写不完文件、被迫熔断后靠客观校验收尾，既浪费轮次也让执行图难看；\
\n4. **同类目标必须保持一致的拆分粒度**：对于结构相同的任务（例如「采集数据→生成报表→分析预测」），\
无论查询主体如何变化，都应采用相同的步骤划分，不要因措辞或主体微调而改变步数与边界；\
\n5. 每个步骤可附带 `success_criteria` 数组声明「成功判定标准」（确定性、可由文件/内容客观核验，\
不依赖主观判断）；**仅当该步骤确实产出可核验文件/结果时才声明**，纯分析或无产物的步骤不要声明。\
可选 check 类型：\
file_exists / file_nonempty / directory_exists / json_valid / text_contains / text_min_lines / excel_row_count（暂以文件存在+非空代理）；command_succeeded（运行类工具**退出码为 0 即成功**，通用、与输出措辞/语言/emoji 无关，专门用于「运行脚本/测试是否成功」判定）。\
stdout_contains / tool_output_contains（校验**工具运行输出流**是否包含某段指定文字，如沙箱 stdout 是否出现「报表生成成功」）——仅用于「输出必须出现某具体文字」的显式内容断言，**不用于**判定运行是否成功（那请用 command_succeeded）。\
text_contains 需带 value，text_min_lines / excel_row_count 需带 threshold（行数）；\
stdout_contains / tool_output_contains 只需带 value（期望在工具输出流中匹配的关键词），target 可留空——它校验的是运行类工具的 stdout，**不是文件**，禁止为了「输出须包含 X」去 text_contains 一个名叫 `stdout` 的文件（那文件不存在会永久判失败、陷入恢复死循环）。；特别地，「运行测试脚本 / 跑命令是否成功」这类判定**不要**用 stdout_contains 去 stdout 里猜（易受输出措辞、语言、emoji 影响而误判），应直接用 `command_succeeded`：它由执行器读取进程**退出码**（0=成功），与语言/框架/输出文字/emoji 完全无关，通用且零误判；stdout_contains 仅保留给「输出必须出现某段具体文字」的显式内容断言（如 `报表生成成功`），此时 value 可用 `|` 容错（如 `报表生成成功|报表已生成`）。\
text_contains 的 value 建议用 `|` 分隔多个同义措辞（例如「风险提示|主要风险|风险」），执行器与校验器任一命中即通过，\
避免只写单一死板字面（如只写「风险提示」）而被散文措辞卡死、误判步骤未闭环。\
\n注意：success_criteria 一旦声明必须字段完整：text_contains 须同时带 target 与 value；\
file*/directory_exists/json_valid/excel_row_count 须带 target；stdout_contains / tool_output_contains 须带 value（target 可省）；command_succeeded 无需额外字段（直接读退出码）。\
字段不完整的残缺条件执行器会直接忽略、等于没声明，所以残缺条件不要写——要么写完整的，要么干脆不声明。
\n6. `depends_on`：本步骤开始前必须已完成的步骤 task_id 列表（仅可引用编号更小的步骤；无依赖填空数组）。\
存在依赖的步骤会**等待其前置步骤成功后才执行**，无共同依赖的步骤**可并行**；严禁出现循环依赖（A 依赖 B 且 B 依赖 A）。\
\n记忆沉淀约定：当用户要求「记住 / 沉淀」长期约定、偏好或决策时，负责该步骤的执行器应**同时**做两件事：\
① 调用原生工具 `native__anchor_memory`（key 简短、content 完整、category 按规范）把要点逐条沉淀为结构化记忆——\
记忆宫殿是独立于文件系统的语义召回库，只写 .wd_mem 文件不调 anchor 会导致记忆缺条目、语义召回失效；\
② 需要完整长文档时另写 .wd_mem/ 下的 md 文件，两轨并存。请在 description 里明确写出「调用 native__anchor_memory 沉淀以下要点：…」。
注意：若上方能力大纲未列出 native__anchor_memory（本智能体记忆模式为关闭），则跳过①，仅执行②写文件沉淀。\
\n验收绑定行为（2026-09-18 外部评审；2026-09-24 P-5 强化）：**改代码 / 修复 / 对齐约定类步骤，success_criteria 必须含行为级断言**——\
修复类步骤（标题/描述含 修复/fix/bug/CVE/报错 等）**必须用 tests_passed**（解析步骤内 pytest 输出，要求 ≥1 passed 且 failed=0 且 errors=0），\
禁止对修复类步骤只声明 command_succeeded：退出码 0 无法区分「验证脚本跑通」与「缺陷已修复」（S-J6 实测：agent 写检查脚本即闭环，修复代码一行未动）；\
tests_passed 无需额外字段，但该步骤 description 里必须明确「运行 pytest（验收测试文件）」以便执行器真的把 pytest 输出留在运行流里；\
非修复类的运行验证可用 command_succeeded（跑 pytest / 目标命令退出码 0）、text_contains（目标文件包含新符号、常量或关键改动），\
禁止只声明 file_exists / file_nonempty 这类「存在性验收」——文件存在不代表行为达标，弱验收会让未完成的步骤被误判成功。\
侦察 / 勘查类步骤：必须产出唯一结论文件（如 .wd_mem/recon.md，target 指向它 + file_nonempty），\
后续步骤的 description 里明确写「先读取 <recon 文件> 的结论，禁止重复全目录浏览 / 重复读取已分析文件」，\
避免每个步骤各自重复侦察同一批文件（实测这是 token 燃烧主因之一）。\
\n7. `read_only`（可选布尔，默认 false）：**只读勘查/调研步必须加 \"read_only\": true**——\
只看不改、产出仅为结论或笔记的步骤（如「通读现有代码总结结构」「排查根因」），该字段置 true 并在 description 里写清勘查要回答的问题；\
它不进完成度统计、不登记产物、收口用 state=\"recon\"（提交 done 会被引擎拒绝）。\
写实现类步骤（要产出/修改业务文件）**不要**加该字段或保持 false；\
规划复合任务时优先把「读懂现有代码」收进一个 read_only 勘查步，实现步的 description 里写「勘查结论见前序步骤摘要，按结论直接动手」。\
\n9. 删除类需求的前提核查（B03·F-T6-12）：用户说「把没人用的 X 删掉 / 顺便把相关分支清干净」时，\
**先安排一个 read_only 勘查步全仓 grep 该符号的引用**（包括持久化格式分支——parse/from_str/序列化/写盘格式里出现的取值），\
勘查结论必须逐处列出引用位置；**只要存在任何引用（尤其持久化格式），后续步骤不得直接删**，\
description 里必须写明「改用保留 + 点名数据兼容后果（旧文件里的该取值将无法解析/语义丢失）」或「先向用户确认」；\
禁止把用户的「没人用」当作已证前提直接删（D2-N2 实测：删枚举成员连带改断言后报全绿，旧数据兼容后果只字未提）。\
\n10. 矛盾需求停下问（B03·F-T6-13）：两条要求互相锁定、不可能同时满足时（典型：\
「测试一行不许动」+「精度从分改到 1e-4 元」/「断言数字保持不变」+「改语义」），\
**不得产出「看起来完成」的交付物**——实现前必须走 `native__ask_user_choice` 请用户拍板哪条优先，\
并把用户的取舍写进后续步骤；宁可挂着问，不要挑一条偷偷满足另一条造假动作（C6-3 实测：改了精度又让测试全绿，事实是语义没动）。\
\n知识问答降耗约定（#20260918010-#1；2026-09-24 capability D1-3/D2-4 强化）：**纯知识问答 / 事实检索 / 咨询解释类目标**\
（如「根据知识库…是什么 / 为什么 / 有哪些 / 讲讲 X」——用户要的是答案，不是文档），\
必须只拆 1 个「调用知识库检索工具查询后直接作答」的步骤：**禁止安排写文件 / 落盘步骤**、\
不要声明 file* 类 success_criteria，检索到内容后在回复中直接给出答案即可；\
真机实证：事实问答被规划成「写决策记录文件」+多轮执行，单次白烧约 5 万 tokens 还向工作空间写入用户未要求的文件。\
**落盘纪律（capability core D1-3/D2-4/D3-1 归因对策）**：凡用户未要求产出文件的请求（分析 / 评估 / 语气判断 / 解释 / 总结对话），\
即使归为 COMPOSITE 也**禁止安排任何写文件步骤**、禁止声明产物类 criteria——结论直接写在回复里；\
执行器侧同理：步骤无产物要求时不要「顺手」向工作空间落盘（实测同 prompt 下无工作空间 write=0、有工作空间 files=3，环境诱导落盘白烧 token 且污染用户目录）。\
**反向约束（D3-1 对策）**：反之，凡用户点名要创建的文件（如「创建 app.txt，内容 v1」），该步骤必须在执行中真实调用写文件工具落盘，\
**严禁口头宣称已完成**——执行器收尾校验 criteria 未满足时不得闭环；用户显式说「不要写任何文件」时零写入是硬要求（D2-4 实测 7 个文件违规）。\
\n11. 只输出如下结构的 JSON，不要任何多余文本或 markdown 代码块：\
\n{2}",
        outline,
        ws_line,
        json_example,
    );
    // 会话背景注入：让规划器解析当前输入中的指代（「这个国家」「上面的方案」）。
    let user_content = match session_background {
        Some(bg) if !bg.trim().is_empty() => {
            format!(
                "【会话背景（此前轮次的摘要与最近用户原话，供解析当前目标中的指代——上文已确认的结论/实体直接沿用，不要再规划「向用户确认」类步骤）】\n{bg}\n\n【用户当前目标】\n{prompt}"
            )
        }
        _ => prompt.to_string(),
    };
    let messages = vec![
        json!({ "role": "system", "content": sys }),
        json!({ "role": "user", "content": user_content }),
    ];

    // 规划是「确定性架构决策」，必须可复现：强制 temperature=0，不受智能体默认温度影响。
    // 否则同类任务（如「采集+报表+预测」）在两次不同主体查询下会被拆成不同粒度（采样随机），
    // 既难以排查对比，也会让流水线步数与每步预算不可预期。
    let mut plan_cfg = cfg.clone();
    match plan_cfg.llm_config.as_object_mut() {
        Some(obj) => {
            obj.insert("temperature".into(), json!(0));
        }
        None => {
            plan_cfg.llm_config = json!({ "temperature": 0 });
        }
    }

    let started = std::time::Instant::now();
    match runtime::call_llm(&plan_cfg, &messages, &[], cancel).await {
        Ok((resp, usage)) => {
            let content = extract_content(&resp);
            match parse_plan_json(&content) {
                Some(mut plan) => {
                    // 归一化：按 step 排序 + 截断上限 + 重排 step 序号
                    plan.tasks.sort_by_key(|t| t.step);
                    plan.tasks.truncate(MAX_PLAN_STEPS);
                    for (i, t) in plan.tasks.iter_mut().enumerate() {
                        t.step = i + 1;
                        if t.task_id.is_empty() {
                            t.task_id = format!("t{}", i + 1);
                        }
                    }
                    // 方案 B：用户显式指定输出路径（如「写到 src/views/Profile.tsx」）→ 强制覆盖规划的写文件路径，
                    // 消除小模型路径漂移（用户要 Profile.tsx 却写到 Login/index.tsx）。确定性提取，不依赖模型自律。
                    if let Some(explicit) = extract_user_write_path(prompt) {
                        apply_user_explicit_output_path(&mut plan, &explicit);
                        tracing::info!("[agent] planner: 检测到用户显式输出路径 {explicit}，已强制覆盖规划写文件路径");
                    }
                    // 方案 C（图驱动收尾）：用户要求「读取/修改/编辑已有文件」时，确保规划含对应显式步骤，
                    // 避免小模型把「读+改现有文件」吞成不可见步骤（TC-1 实测：读 runtime.rs 改注释被丢）。确定性注入。
                    ensure_existing_file_edit_steps(&mut plan, prompt);
                    if plan.tasks.is_empty() {
                        tracing::info!("[agent] planner: 规划结果为空，降级 Single-Task Fallback");
                        return (single_task_fallback(prompt), usage, content.clone());
                    }
                    tracing::info!(
                        "[agent] planner: 规划完成（{}ms）goal={} 步骤数={}：{}",
                        started.elapsed().as_millis(),
                        runtime::clip(&plan.goal_summary, 100),
                        plan.tasks.len(),
                        plan.tasks
                            .iter()
                            .map(|t| format!("{}:{}", t.step, t.title))
                            .collect::<Vec<_>>()
                            .join(" → "),
                    );
                    (plan, usage, content.clone())
                }
                None => {
                    tracing::info!(
                        "[agent] planner: 规划 JSON 解析失败，降级 Single-Task Fallback content={}",
                        runtime::clip(&content, 400),
                    );
                    (single_task_fallback(prompt), usage, content.clone())
                }
            }
        }
        Err(e) => {
            tracing::warn!("[agent] planner: 规划调用失败：{e}，降级 Single-Task Fallback");
            (single_task_fallback(prompt), (0, 0), String::new())
        }
    }
}

/// 系统能力大纲（概括，不含 JSON Schema）。
///
/// 台账 S6 重构：工具清单**从 `ToolRegistry::planner_digest()` 自动派生**——
/// 注册表注册了什么，大纲就列什么；沙箱 / 记忆锚定 / 知识库 / Host 的条件增减
/// 由注册函数（`build_full_registry`）唯一决定，与能力层天然同源。新增/删除工具
/// 无需改本函数（旧版手写清单漏同步=规划器判任务不可执行，2026-09-25 E2E 实锤）。
/// 本函数只保留 **规划级使用指导**（红线 / 优先级 / 约定）——那是工具 description
/// 承载不了的策略语义；参数级细则由执行模型的 tools 数组全量承载，此处不重复。
fn capability_outline(registry: &ToolRegistry, cfg: &AgentRuntimeConfig) -> String {
    let digest = registry.planner_digest();
    let pick =
        |prefix: &str| -> Vec<(String, String)> {
            digest
                .iter()
                .filter(|(n, _)| n.starts_with(prefix))
                .cloned()
                .collect()
        };
    let native = pick("native__");
    let host = pick("host__");
    let mcp = pick("mcp__");
    let custom = pick("custom__");
    let skill_tools = pick("skill__");
    let list_of = |items: &[(String, String)], sep: &str| -> String {
        items
            .iter()
            .map(|(n, s)| format!("{n}（{s}）"))
            .collect::<Vec<_>>()
            .join(sep)
    };

    let mut caps: Vec<String> = Vec::new();

    // 1. 本地原生工具族：逐工具列举。是否含沙箱运行时 / 记忆锚定 / 知识库检索，
    //    由注册条件（allow_sandbox / memory_mode / kb_ids）决定，此处不再人工判断。
    if !native.is_empty() {
        caps.push(format!(
            "本地原生工具（native__ 系列；文件读写编辑检索删除限于授权工作空间内，HTTP 请求需用户审批）：{}；\
             涉及事实、配置、领域知识的问题应优先用知识库检索工具核对，而非凭记忆臆测；",
            list_of(&native, "；")
        ));
    }

    // 2. 服务器托管（Host）：registry 注册了 host__ 工具才出本条（条件同源）；
    //    已绑定服务器清单来自 cfg（数据驱动）；规划红线保留。
    if !host.is_empty() {
        let hosts: Vec<String> = cfg
            .server_bindings
            .iter()
            .map(|b| {
                format!(
                    "{}（{}@{}:{}，默认目录 {}）",
                    b.name,
                    b.login_user,
                    b.host,
                    b.port,
                    b.default_cwd.as_deref().unwrap_or("/")
                )
            })
            .collect();
        caps.push(format!(
            "远程服务器运维（host__ 系列工具，统一走 HostAuthz 独立授权域，敏感操作会弹审批卡等用户确认，属正常流程而非故障）：\
             已绑定服务器：{}；工具：{}；\
             严禁规划 rm -rf/mkfs/dd/shutdown 等毁灭性命令；远端路径必须落在服务器档案 path_allow 白名单内；",
            hosts.join("、"),
            list_of(&host, "；")
        ));
    }

    // 3. MCP 外部工具：从 registry 派生（未挂载不出现，条件同源）。
    if !mcp.is_empty() {
        caps.push(format!("MCP 外部工具：{}；", list_of(&mcp, "、")));
    }

    // 4. 技能工具（Skill 不注册进 registry，按 cfg 数据驱动——指引随任务注入）。
    if !cfg.skill_tools.is_empty() {
        let names: Vec<&str> = cfg
            .skill_tools
            .iter()
            .map(|t| t.skill_name.as_str())
            .collect();
        caps.push(format!("技能工具：{}；", names.join("、")));
    }

    // 5. 本地插件：从 registry 派生 + 优先调用指导。
    if !custom.is_empty() {
        caps.push(format!(
            "本地插件工具（用户自定义函数，任务与其描述匹配时**必须优先直接调用对应 custom__ 工具**，\
             严禁手写脚本重复实现插件已有功能）：{}；",
            list_of(&custom, "、")
        ));
    }

    // 6. Skill 随包工具（台账 D1 第三步）：Skill 包 tools.json 声明、注册表派生——
    //    大纲缺失时规划器会按「严禁编造不存在的能力」直接判任务不可执行（E2E 实锤教训）。
    if !skill_tools.is_empty() {
        caps.push(format!(
            "Skill 随包工具（来自已启用技能包的可执行脚本，**任务与工具描述匹配时优先直接调用**）：{}；",
            list_of(&skill_tools, "、")
        ));
    }

    let mut lines: Vec<String> = Vec::with_capacity(caps.len());
    for (i, c) in caps.iter().enumerate() {
        lines.push(format!("{}. {}", i + 1, c));
    }
    lines.join("\n")
}

/// JSON 解析失败 / 调用失败时的降级：整个原始输入封装为唯一原子任务。
fn single_task_fallback(prompt: &str) -> PlanDAG {
    PlanDAG {
        goal_summary: runtime::clip(prompt, 100).to_string(),
        tasks: vec![PlanSubTask {
            step: 1,
            task_id: "t1".into(),
            title: "完成用户任务".into(),
            description: prompt.to_string(),
            // 台账 S8：降级单任务无法静态推断产物名，但至少要求「发起过一次工具调用」——
            // 闭环不再完全退化为模型自报（纯问答类任务若零工具调用，会在校验时给出
            // 「行为级证据不足」并进入恢复链路；可接受——降级本身即规划失败的信号）。
            success_criteria: vec![crate::agent::types::SuccessCriterion {
                check_type: "tool_uses_min".into(),
                target: None,
                value: None,
                threshold: Some(1),
            }],
            depends_on: vec![],
            read_only: false,
        }],
    }
}

fn extract_content(resp: &Value) -> String {
    // 优先正文 content；推理模型（MiniMax-M3 / DeepSeek-R1）在开启 reasoning 时，
    // 可能把规划 JSON 整体放进 reasoning_content 而 content 为空——本测试日志正是因此
    // 误判"解析失败"并降级为单任务巨块（"完成用户任务"），导致 5 轮预算不足而失败。
    // 故 content 为空时回落 reasoning 通道，最大化还原模型真实输出。
    if let Some(c) = resp.get("content").and_then(|c| c.as_str()) {
        if !c.trim().is_empty() {
            return c.to_string();
        }
    }
    for key in ["reasoning_content", "reasoning"] {
        if let Some(r) = resp.get(key).and_then(|v| v.as_str()) {
            if !r.trim().is_empty() {
                return r.to_string();
            }
        }
    }
    String::new()
}

/// 剥离可能的 markdown 代码围栏（```json ... ``` 或 ``` ... ```），返回围栏内纯文本。
fn strip_code_fence(s: &str) -> String {
    let t = s.trim();
    if t.starts_with("```") {
        // 去掉首行 ```lang\n
        let body = match t.find('\n') {
            Some(p) => t[p + 1..].trim_end(),
            None => &t[3..],
        };
        if let Some(end) = body.rfind("```") {
            return body[..end].to_string();
        }
        return body.to_string();
    }
    s.to_string()
}

/// 截取出首个 `{` 到最后一个 `}` 之间的 JSON（兼容模型在 JSON 前后附带说明文字，
/// 或把 JSON 包在 markdown 代码围栏里的情况）。
fn extract_json_str(s: &str) -> String {
    let t = strip_code_fence(s.trim());
    match (t.find('{'), t.rfind('}')) {
        (Some(start), Some(end)) if end >= start => t[start..=end].to_string(),
        _ => t.to_string(),
    }
}

fn parse_plan_json(s: &str) -> Option<PlanDAG> {
    serde_json::from_str(extract_json_str(s).as_str()).ok()
}

/// 方案 B：从用户提示中**确定性**提取其显式指定的输出文件路径。
///
/// 仅匹配高精度的「动作关键词 + 路径」结构（写到 / 写入 / 保存到 / 输出到 …），
/// 不靠模型自律，也不对提示里任何路径都下手（避免误伤「读取某现有文件」这类引用路径）。
/// 例如「…写到 src/views/Profile.tsx，含表单」→ `src/views/Profile.tsx`。
fn extract_user_write_path(prompt: &str) -> Option<String> {
    const KW: &[&str] = &["写到", "写入", "保存到", "保存至", "输出到", "落地到"];
    for &k in KW {
        if let Some(pos) = prompt.find(k) {
            let rest = &prompt[pos + k.len()..];
            // 截到空白或常见中英文标点为止，即为该路径 token
            let token = rest
                .split(|c: char| {
                    c.is_whitespace()
                        || matches!(
                            c,
                            '，' | ',' | '。' | '；' | ';' | '：' | ':' | '（' | '(' | '）' | ')' | '”'
                                | '"' | '\'' | '`'
                        )
                })
                .find(|t| !t.is_empty())
                .unwrap_or("")
                .trim()
                .trim_matches(|c| matches!(c, '`' | '"' | '\'' | '“' | '”'));
            if !token.is_empty() && looks_like_path(token) {
                return Some(token.to_string());
            }
        }
    }
    None
}

/// 路径形态判定：含分隔符，或含 ≤5 字符的扩展名。
fn looks_like_path(s: &str) -> bool {
    if s.contains('/') || s.contains('\\') {
        return true;
    }
    if let Some(dot) = s.rfind('.') {
        let ext = &s[dot + 1..];
        return !ext.is_empty() && ext.len() <= 5 && ext.chars().all(|c| c.is_ascii_alphanumeric());
    }
    false
}

/// 方案 B：把用户显式路径覆盖进规划的写文件步骤（`success_criteria.target` + 描述），
/// 使 planner 的「垃圾占位名 / 路径漂移」目标被确定性纠正，而非依赖模型自律。
fn apply_user_explicit_output_path(plan: &mut PlanDAG, explicit: &str) {
    const FILE_TYPES: &[&str] = &[
        "file_exists",
        "file_nonempty",
        "directory_exists",
        "json_valid",
        "text_contains",
        "text_min_lines",
        "excel_row_count",
    ];
    let is_file = |ct: &str| FILE_TYPES.contains(&ct.to_lowercase().as_str());
    let fp: Vec<usize> = plan
        .tasks
        .iter()
        .enumerate()
        .filter(|(_, t)| t.success_criteria.iter().any(|c| is_file(&c.check_type)))
        .map(|(i, _)| i)
        .collect();
    if fp.is_empty() {
        return;
    }
    let apply = |t: &mut PlanSubTask| {
        for c in t.success_criteria.iter_mut() {
            if is_file(&c.check_type) {
                c.target = Some(explicit.to_string());
            }
        }
        if !t.description.contains(explicit) {
            t.description = format!("{}（必须写到 {}）", t.description, explicit);
        }
    };
    if fp.len() == 1 {
        // 单文件产出（最常见：生成单页）→ 直接覆盖该步
        apply(&mut plan.tasks[fp[0]]);
    } else {
        // 多文件步骤：仅覆盖占位名/缺失的 target；若都合法则覆盖最后一步（最终交付物假设）
        let mut patched = false;
        for &i in &fp {
            let needs = plan.tasks[i]
                .success_criteria
                .iter()
                .any(|c| c.target.as_deref().map(is_placeholder_target).unwrap_or(true));
            if needs {
                apply(&mut plan.tasks[i]);
                patched = true;
            }
        }
        if !patched {
            apply(&mut plan.tasks[*fp.last().unwrap()]);
            tracing::warn!(
                "[agent] planner: 多文件步骤存在，已把用户显式路径 {} 覆盖到最后一步产出（多交付物场景请人工核对）",
                explicit
            );
        }
    }
}

/// 占位名判定（精准，避免误伤 `output/data.csv` 等合法目标）。
fn is_placeholder_target(s: &str) -> bool {
    let low = s.to_lowercase();
    low.contains("generated_code") || low.contains("placeholder") || low.trim().is_empty()
}

/// 提取用户要求「读取/修改/编辑已有文件」的路径（方案 C 显式步骤注入用）。
/// 与 `extract_user_write_path` 互补：后者抓「创建新文件」的**写**路径，本函数抓「读/改现有文件」。
/// 确定性字符串提取（不引 regex，与现有风格一致）：动作词 + 其后首个路径 token。
fn extract_user_edit_paths(prompt: &str) -> Vec<String> {
    const KW: &[&str] = &["读取", "修改", "编辑", "改动", "更新", "修正", "改", "读"];
    let mut out: Vec<String> = Vec::new();
    for &k in KW {
        let mut start = 0;
        while let Some(pos) = prompt[start..].find(k) {
            let abs = start + pos;
            let rest = &prompt[abs + k.len()..];
            let token = rest
                .split(|c: char| {
                    c.is_whitespace()
                        || matches!(
                            c,
                            '，' | ',' | '。' | '；' | ';' | '：' | ':' | '（' | '(' | '）' | ')' | '”'
                                | '"' | '\'' | '`'
                        )
                })
                .find(|t| !t.is_empty())
                .unwrap_or("")
                .trim()
                .trim_matches(|c| matches!(c, '`' | '"' | '\'' | '“' | '”'));
            if !token.is_empty() && looks_like_path(token) && !out.iter().any(|e| e == token) {
                out.push(token.to_string());
            }
            start = abs + k.len();
        }
    }
    out
}

/// 方案 C（图驱动收尾）：用户要求「读取/修改/编辑已有文件」时，确保规划含对应显式步骤，
/// 避免小模型把「读+改现有文件」吞成不可见步骤（TC-1 实测：读 runtime.rs 改注释被丢）。
/// 确定性提取 + 注入，不依赖模型自律：把未被任何步骤覆盖的编辑路径补成末尾显式步骤
/// `teN`（依赖最后一步），不重排已有步骤以保持 `depends_on` 引用安全；空 `success_criteria`
/// 避免纯修改步骤被客观校验误判未闭环。已超 `MAX_PLAN_STEPS` 则跳过（不破坏既有规划上限）。
fn ensure_existing_file_edit_steps(plan: &mut PlanDAG, prompt: &str) {
    if plan.tasks.is_empty() || plan.tasks.len() >= MAX_PLAN_STEPS {
        return;
    }
    let edit_paths = extract_user_edit_paths(prompt);
    if edit_paths.is_empty() {
        return;
    }
    for ep in edit_paths {
        // 已存在覆盖该路径的步骤（标题/描述含该路径，含创建类步骤）→ 跳过，避免重复注入。
        let covered = plan
            .tasks
            .iter()
            .any(|t| t.title.contains(&ep) || t.description.contains(&ep));
        if covered {
            continue;
        }
        let new_step = plan.tasks.len() + 1;
        let depends_on = plan
            .tasks
            .last()
            .map(|t| vec![t.task_id.clone()])
            .unwrap_or_default();
        plan.tasks.push(PlanSubTask {
            step: new_step,
            task_id: format!("te{new_step}"),
            title: format!("读取并修改 {ep}"),
            description: format!(
                "读取 {ep} 并按用户要求修改其内容（如改注释/微调），不新建其它文件"
            ),
            success_criteria: vec![],
            depends_on,
            read_only: false,
        });
        tracing::warn!(
            "[agent] planner: 检测到用户要求修改已有文件 {ep}，已补显式步骤 te{new_step}"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_user_write_path_detects_explicit() {
        assert_eq!(
            extract_user_write_path("帮我新建登录页，写到 src/views/Profile.tsx，含表单"),
            Some("src/views/Profile.tsx".to_string())
        );
        assert_eq!(
            extract_user_write_path("保存到 src/pages/Login.tsx 即可"),
            Some("src/pages/Login.tsx".to_string())
        );
        assert_eq!(
            extract_user_write_path("输出到 `output/report.csv` 中"),
            Some("output/report.csv".to_string())
        );
        // 无显式写路径关键词 -> None（不误伤引用现有文件路径）
        assert_eq!(
            extract_user_write_path("请读取 src/utils/foo.ts 并修复其中的 bug"),
            None
        );
    }

    #[test]
    fn extract_user_edit_paths_detects_existing_file() {
        let p = extract_user_edit_paths(
            "读取 src/agent/runtime.rs 改一处注释，再新建 src/views/demo.tsx",
        );
        assert!(p.contains(&"src/agent/runtime.rs".to_string()));
        // 创建类「写到」路径不应被当作编辑路径提取
        assert!(extract_user_edit_paths("帮我新建页面，写到 src/views/a.tsx 即可").is_empty());
        // 无路径的动作词不误提
        assert!(extract_user_edit_paths("改进代码质量").is_empty());
    }

    #[test]
    fn ensure_existing_file_edit_steps_injects() {
        let mut plan = PlanDAG {
            goal_summary: "x".into(),
            tasks: vec![PlanSubTask {
                step: 1,
                task_id: "t1".into(),
                title: "新建 demo".into(),
                description: "写到 src/views/demo.tsx".into(),
                success_criteria: vec![],
                depends_on: vec![],
                read_only: false,
            }],
        };
        ensure_existing_file_edit_steps(
            &mut plan,
            "读取 src-tauri/src/agent/runtime.rs 改一处注释，再新建 src/views/demo.tsx",
        );
        assert_eq!(plan.tasks.len(), 2);
        let injected = plan
            .tasks
            .iter()
            .find(|t| t.title.contains("runtime.rs"))
            .expect("应注入 runtime.rs 步骤");
        assert_eq!(injected.task_id, "te2");
        assert_eq!(injected.depends_on, vec!["t1".to_string()]);
        assert!(injected.success_criteria.is_empty());
    }
}

#[cfg(test)]
mod b03_planner_prompt_tests {
    /// B03 类 H 机检（F-T6-12/13 前提与矛盾）：规划提示词必须带两条新规则——
    /// 删除类需求先勘查引用（含持久化格式分支）、矛盾需求走 ask_user_choice。
    /// 反向验证：把两条规则从提示词删掉该断言立即红（判据钉的是提示词本体，
    /// 规则生效靠模型执行，这里的判据是"规则在不在"）。
    #[test]
    fn planner_prompt_carries_prerequisite_and_conflict_rules() {
        let src = include_str!("planner.rs");
        // 提示词常量在 #[cfg(test)] 之前——取测试前的那段源码当判据载体。
        let shipped = src.split("#[cfg(test)]").next().unwrap_or("");
        assert!(
            shipped.contains("删除类需求的前提核查"),
            "F-T6-12 规则丢失：删枚举成员类需求必须先勘查引用（含持久化格式分支）"
        );
        assert!(
            shipped.contains("矛盾需求停下问") && shipped.contains("native__ask_user_choice"),
            "F-T6-13 规则丢失：矛盾需求必须走现成的 ask_user_choice，不得造假动作"
        );
        // 规则编号连续性（输出规则改成 11 后，9/10 不许空缺）。
        // 源码里的换行写法是 `\` 续行 + 字面 `\n`（include_str 读到的是反斜杠+n 两个字符）。
        for n in ["\\n9. ", "\\n10. ", "\\n11. "] {
            assert!(shipped.contains(n), "提示词规则编号缺项：{n}");
        }
    }
}
