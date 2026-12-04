import { isTauri } from '@/core/config'

/**
 * 应用自动更新（Tauri updater）。
 *
 * 射程：只在 Tauri 壳里有意义。浏览器降级运行（`pnpm dev` 无壳）时
 * `isTauri` 为 false，所有函数按「无更新」静默返回，不抛错——否则会污染
 * 浏览器态的启动日志，且与沙箱页那套「无壳即跳过」的既有口径一致。
 *
 * 为什么 `Update` 对象不放 Redux：它带下载/安装的实例方法，是不可序列化对象，
 * 塞进 store 会破坏 devtools 与时间旅行。这里在模块内暂存最近一次 check 的结果，
 * Redux 只存可序列化的元信息（版本号 / 更新说明），安装时用暂存对象、丢了再 check 一次。
 */
export interface UpdateMeta {
  /** 新版本号 */
  version: string
  /** Release 正文（GitHub 上是 Markdown，可能为空） */
  body?: string
  /** 发布时间（ISO 串） */
  date?: string
}

export type InstallStage = 'downloading' | 'installing'

export interface InstallProgress {
  stage: InstallStage
  /** 0-100；下载阶段封顶 95，因为安装阶段插件不给细粒度回调 */
  pct: number
}

type PendingUpdate = import('@tauri-apps/plugin-updater').Update | null

let pending: PendingUpdate = null

/** 拉一次 latest.json 并与当前版本比对。网络失败抛错，由调用方决定提示方式。 */
export async function fetchUpdate(): Promise<UpdateMeta | null> {
  if (!isTauri) return null
  const { check } = await import('@tauri-apps/plugin-updater')
  const update = await check()
  pending = update
  if (!update) return null
  return { version: update.version, body: update.body ?? undefined, date: update.date }
}

/**
 * 下载并安装，装完重启应用。
 *
 * 注意：调用即假定用户已确认。Windows 走 NSIS/MSI 时会由安装器接管进程，
 * `relaunch()` 可能不会返回；macOS/Linux 则下载完就地替换再重启。
 */
export async function installUpdate(onProgress?: (p: InstallProgress) => void): Promise<void> {
  if (!isTauri) throw new Error('当前不是桌面客户端运行环境，无法安装更新')
  const { check } = await import('@tauri-apps/plugin-updater')
  const update = pending ?? (await check())
  if (!update) {
    pending = null
    throw new Error('没有可安装的更新（发布方可能已撤下该版本）')
  }
  let total = 0
  let received = 0
  await update.downloadAndInstall((event) => {
    switch (event.event) {
      case 'Started': {
        total = event.data.contentLength ?? 0
        received = 0
        onProgress?.({ stage: 'downloading', pct: 1 })
        break
      }
      case 'Progress': {
        received += event.data.chunkLength
        // 没有 contentLength（服务端未给）时无法算百分比，交给上层缓动兜底
        const pct = total > 0 ? Math.min(95, Math.round((received / total) * 100)) : 0
        onProgress?.({ stage: 'downloading', pct })
        break
      }
      case 'Finished': {
        onProgress?.({ stage: 'installing', pct: 100 })
        break
      }
    }
  })
  pending = null
  const { relaunch } = await import('@tauri-apps/plugin-process')
  await relaunch()
}
