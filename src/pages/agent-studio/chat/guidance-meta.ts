/**
 * 运行中追加引导（T5-b）的展示口径。
 *
 * 状态词有三处：Rust `src-tauri/src/agent/engine/guidance.rs::inject_status`（判据与写侧）、
 * 库表 `agent_run_inject.status`（schema v50，审计唯一事实源）、这里（人读标签）。
 * 键集由 `chat/guidance.test.ts` 从 Rust 源码抠出来比对——手抄的清单永远绿，
 * 后端加一档时这里不会自己变长，要等用户在界面上看到一个裸状态码才被发现。
 */
export const GUIDANCE_STATUS_LABELS = {
  queued: '已排队 · 下一个工具轮边界生效',
  delivered: '已生效 · 已在工具轮边界注入',
  dropped: '未生效 · 运行在此之前已结束',
} as const

export type GuidanceStatus = keyof typeof GUIDANCE_STATUS_LABELS

/** 状态 → 中文标签。未登记的取值原样暴露，不兜成「未知」（兜了就把漂移藏起来了）。 */
export function guidanceStatusLabel(status: string): string {
  return GUIDANCE_STATUS_LABELS[status as GuidanceStatus] ?? status
}

/**
 * 输入框在运行中的提示语。这条文案是判据的一部分：
 * 用户必须能从一句话里看出「现在能发」且「不会打断当前这一步」。
 */
export const GUIDANCE_COMPOSER_HINT =
  '运行中追加引导：Enter 排队，将在下一个工具轮边界生效（不打断当前这一步）'
