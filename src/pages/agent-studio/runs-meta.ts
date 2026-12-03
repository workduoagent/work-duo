/**
 * 运行记录的展示口径（纯数据，与页面渲染分离以便断言）。
 *
 * 单独成文件的理由：状态集合是后端状态机（`src-tauri/src/agent/run.rs::status`）的镜像，
 * 加一个状态却忘了配中文标签/语义色，页面会直接显示 `undefined` ——
 * 这类"枚举对齐"错误只能靠测试挡，靠肉眼扫是扫不出来的。
 */
import type { TagVariant } from '@/components/ui'
import type { AgentRunStatus } from '@/types/database'

/** 状态 → 中文标签与语义色。`awaiting_decision` 由 M1 决策中枢置位，先给好展示口径。 */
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
  orphaned: '进程中断（无归属遗留）',
  /** T2：跑完了，但工程自己声明的构建/测试/lint 不绿——"这次交付能用"不成立。 */
  health_failed: '活体检查未通过（构建/测试不绿）',
}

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
