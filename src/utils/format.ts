const dateFormatter = new Intl.DateTimeFormat('zh-CN', {
  dateStyle: 'medium',
  timeStyle: 'short',
})

export function formatDateTime(input: Date | string | number): string {
  const d = toDate(input)
  return d ? dateFormatter.format(d) : '-'
}

export function formatRelativeTime(input: Date | string | number): string {
  const d = toDate(input)
  if (!d) return '-'
  const diff = Date.now() - d.getTime()
  const sec = Math.round(diff / 1000)
  if (sec < 60) return '刚刚'
  const min = Math.round(sec / 60)
  if (min < 60) return `${min} 分钟前`
  const hr = Math.round(min / 60)
  if (hr < 24) return `${hr} 小时前`
  const day = Math.round(hr / 24)
  if (day < 30) return `${day} 天前`
  return formatDateTime(input)
}

export function truncate(text: string, max = 50): string {
  if (text.length <= max) return text
  return `${text.slice(0, max)}…`
}

/**
 * 字节数格式化为可读体积（最小单位 KB，不显示 B）。
 * 例如 0 → "0 KB"、500 → "0.5 KB"、1536 → "1.5 KB"、1048576 → "1 MB"。
 * 用户约定：体积展示最小到 KB，避免出现 "B" 这类无意义的极小单位。
 */
export function formatBytes(bytes: number): string {  if (bytes < 0) return '-'
  const units = ['KB', 'MB', 'GB', 'TB']
  let value = bytes / 1024
  let unit = 0
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024
    unit += 1
  }
  return `${value.toFixed(value >= 10 || unit === 0 ? 0 : 1)} ${units[unit]}`
}

/**
 * 时长格式化（运行墙钟用）：`820ms` / `2.0s` / `46s` / `3m12s` / `1h04m`。
 * 运行记录页要一眼看出"这轮跑了多久还卡着"，10 秒内给一位小数，之后按整秒。
 */
export function formatDuration(ms: number): string {
  if (!Number.isFinite(ms) || ms < 0) return '—'
  if (ms < 1000) return `${Math.round(ms)}ms`
  if (ms < 10_000) return `${(ms / 1000).toFixed(1)}s`
  const s = Math.round(ms / 1000)
  if (s < 60) return `${s}s`
  const m = Math.floor(s / 60)
  if (m < 60) return `${m}m${String(s % 60).padStart(2, '0')}s`
  return `${Math.floor(m / 60)}h${String(m % 60).padStart(2, '0')}m`
}

function toDate(input: Date | string | number): Date | null {
  const d = input instanceof Date ? input : new Date(input)
  return Number.isNaN(d.getTime()) ? null : d
}
