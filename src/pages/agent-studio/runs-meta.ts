/**
 * 运行记录的展示口径（纯数据，与页面渲染分离以便断言）。
 *
 * 单独成文件的理由：状态集合是后端状态机（`src-tauri/src/agent/run.rs::status`）的镜像，
 * 加一个状态却忘了配中文标签/语义色，页面会直接显示 `undefined` ——
 * 这类"枚举对齐"错误只能靠测试挡，靠肉眼扫是扫不出来的。
 */
import type { TagVariant } from '@/components/ui'
import type { AgentRunStatus } from '@/types/database'

/**
 * 状态 → 中文标签与语义色。
 * `awaiting_decision` 自 T5-a 起**真的有产生方**了（此前只是给好的展示口径）：
 * 四类人工卡片挂起期间由 `run::awaiting_decision` 置位，收到决策/超时后翻回 `running`。
 * 它是**活的半终态**：`live` 判定要算它，但 `is_terminal_status` 不算（见 run.rs 单测）。
 */
export const STATUS_META: Record<AgentRunStatus, { label: string; variant: TagVariant }> = {
  running: { label: '进行中', variant: 'brand' },
  awaiting_decision: { label: '等待决策', variant: 'warn' },
  succeeded: { label: '成功', variant: 'success' },
  partial: { label: '有跳过', variant: 'warn' },
  failed: { label: '失败', variant: 'danger' },
  cancelled: { label: '已取消', variant: 'neutral' },
  blocked: { label: '中断', variant: 'warn' },
}

/** 筛选器里的状态顺序（按"最需要被看见"排：在跑的、等人的、打折的、坏掉的）。 */
export const STATUS_ORDER: AgentRunStatus[] = [
  'running',
  'awaiting_decision',
  'succeeded',
  'partial',
  'failed',
  'cancelled',
  'blocked',
]

/**
 * 终态原因码 → 中文（`agent_run.ended_reason`，与 Rust `run::reason` 同源）。
 * 未命中时原样显示码值——诚实暴露"这里有个我没配标签的原因"，
 * 比兜一个"未知"把信息吃掉好。
 */
export const ENDED_REASON_LABELS: Record<string, string> = {
  done: '正常完成',
  completed_with_skips: '跑完但有步骤未真正完成',
  user_cancel: '用户取消',
  run_budget_exhausted: '运行预算耗尽',
  panic: '引擎内部异常',
  llm_error: '模型调用报错',
  /** 进程中断，且中断前**正在干活**（`run::reason::ORPHANED`）。 */
  orphaned: '进程中断（无归属遗留）',
  /** T5-a：进程中断，但中断前那张卡片正在**等人点头**（`run::reason::ORPHANED_AWAITING`）。
   *  与上一条必须分开读：这条的意思是"没人答它就停在那儿了"，不是"跑到一半被杀"。 */
  orphaned_awaiting: '进程中断（当时正在等你决策）',
  /** T2：跑完了，但工程自己声明的构建/测试/lint 不绿——"这次交付能用"不成立。 */
  health_failed: '活体检查未通过（构建/测试不绿）',
  /** B01·F-T6-04/05：跑完了，但写了类步骤一个业务文件都没改——"跑完了"不等于"干成了"。 */
  no_effective_change: '零交付（没有任何业务文件改动）',
}

/**
 * 断点续跑「为什么不能续」→ 中文（与 Rust `commands::resume_block` 同源，T5-c）。
 * 后端已经把 `blockedDetail` 写成完整一句，这张表只在**后端没给文案**时兜底；
 * 兜底也原样显示裸码而不是写「未知」——露出来比吃掉好（同 ENDED_REASON_LABELS 的口径）。
 */
export const RESUME_BLOCK_LABELS: Record<string, string> = {
  no_run: '台账里查不到这次运行',
  no_agent: '角色已删除，运行配置无从装配',
  not_interrupted: '那次运行已经跑完，没有断点可接',
  still_active: '那次运行还没结束，续跑不抢当前这条',
  no_session: '没有会话归属，图里的节点无从定位',
  no_workspace: '没绑定工作目录，计划就落在那儿的实体图里',
  no_graph: '这份工作目录的实体图打不开',
  no_plan: '图里已不属于这次运行的计划（被后来的任务作废）',
  already_done: '每一步都已闭环，没有要接着做的',
  already_resumed: '这次运行已经被别的运行接过',
}

export function resumeBlockLabel(code: string | undefined): string {
  if (!code) return '—'
  return RESUME_BLOCK_LABELS[code] ?? code
}

/** 哪些终态才谈得上"从断点继续"（与 Rust `prepare_resume` 的判据一致，别在这里放宽）。 */
export const RESUMABLE_STATUSES: AgentRunStatus[] = ['blocked', 'cancelled']

/** 资产快照分组标题（`kind` 与 Rust `agent/run.rs::pin_kind` 同源）。 */
export const PIN_KIND_LABELS: Record<string, string> = {
  role: '角色定义',
  skill: '技能',
  mcp_server: 'MCP 服务',
  mcp_tool: 'MCP 工具',
  plugin: '本地插件',
  knowledge: '知识库',
  server: '服务器',
  /** M2 三层指令：起播时装载进系统提示的规矩文件（全局层 / 子目录层），ref_name 是层名。 */
  rule: '规矩文件',
}

export function endedReasonLabel(reason: string | undefined): string {
  if (!reason) return '—'
  return ENDED_REASON_LABELS[reason] ?? reason
}

/**
 * 文件变更类工具的操作动词 → 中文（`agent_run_change.op`，与 Rust `ToolBehavior.op` 同源）。
 * 未命中时原样显示——与 `ENDED_REASON_LABELS` 同一口径：宁可露一个裸码，
 * 也不兜一个「改动」把"到底是移动还是删除"这件事吃掉（这两者的撤销方式根本不同）。
 */
export const CHANGE_OP_LABELS: Record<string, string> = {
  write: '写入',
  edit: '编辑',
  replace: '批量替换',
  delete: '删除',
  move: '移动/重命名',
}

/**
 * 一块改动的一句话说明（T3-b）。
 *
 * 行号分「改前 / 改后」两套是因为撤销按**改后**行号定位，而块与块之间会互相挪行——
 * 只报一个数字，用户按它去当前文件里找会找不到（前面那块的行数差已经把它推走了）。
 */
export function hunkLabel(h: {
  oldStart: number
  old: string[]
  newStart: number
  new: string[]
}): string {
  if (h.old.length === 0) return `新增 ${h.new.length} 行（改后第 ${h.newStart + 1} 行起）`
  if (h.new.length === 0) return `删除 ${h.old.length} 行（改前第 ${h.oldStart + 1} 行起）`
  return `替换 ${h.old.length} 行为 ${h.new.length} 行（改前第 ${h.oldStart + 1} 行起）`
}

/**
 * 快照体积的人读写法。
 *
 * 直接 `(n / 1024).toFixed(0) + ' KB'` 的坑是真机点验时看见的：三个小文件共 83 字节，
 * 运行前快照那行显示成「3 个文件 / 0 KB」——用户读到的是"这快照是空的、回退大概不管用"，
 * 而它完全能用。小于 1 KB 就照实报字节。
 */
export function snapshotBytes(n: number | undefined): string {
  if (n === undefined) return ''
  if (n < 1024) return `${n} B`
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(0)} KB`
  return `${(n / 1024 / 1024).toFixed(1)} MB`
}

/**
 * 成本归因三条对账判据的人读名字（`run-cost.ts` 的 `checks` 键）。
 *
 * 判据不成立时界面要说出**是哪一条**没过、以及它没过意味着什么——
 * 直接甩 `usageWithinLedger` 这种字段名等于把排错成本推给用户。
 * 键集与 Rust/TS 两侧的 checks 由 `runs.test.ts` 从源码抠出来对账，不靠手抄。
 */
export const COST_CHECK_LABELS: Record<string, string> = {
  usageWithinLedger:
    '逐次用量事件之和没有超过台账记账（超了就是把同一笔数了两遍，或台账根本没更新）',
  ledgerMatchesTaskDone:
    '台账记账与终态事件报的总数一致（两个独立写入点，不一致说明有一边在说谎）',
  wallWithinRun:
    '各步骤墙钟合计没有超过整轮耗时（超了说明步骤区间被算重了）',
}
