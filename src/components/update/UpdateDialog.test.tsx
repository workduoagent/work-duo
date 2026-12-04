import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { App as AntdApp } from 'antd'
import { Provider } from 'react-redux'
import { configureStore } from '@reduxjs/toolkit'
import updateReducer, {
  checkAppUpdate,
  dismissUpdate,
  selectUpdateDot,
  type UpdateState,
} from '@/core/store/slices/updateSlice'
import { fetchUpdate, installUpdate } from '@/core/update'
import { UpdateDialog } from './UpdateDialog'

/**
 * 自动更新链路回归。
 *
 * 锁住三条只有跑起来才会发现的不变量：
 *  1. **开机自查失败不留错误态**（silent）：离线/内网取不到 latest.json 是常态，
 *     若进 error 态，用户什么都没点就看到「检查失败」；
 *  2. 「稍后再说」只压当前版本：同一版本不再催红点，出下一版必须重新催；
 *  3. 弹窗点「立即更新」确实把进度回调接到进度条上（没有进度条时用户会以为卡死）。
 */

vi.mock('@/core/update', () => ({
  fetchUpdate: vi.fn(),
  installUpdate: vi.fn(),
}))

function makeStore(update?: UpdateState) {
  return configureStore({
    reducer: { update: updateReducer },
    preloadedState: update ? { update } : undefined,
  })
}

const AVAILABLE: UpdateState = {
  status: 'available',
  available: { version: '9.9.9', body: '修了某个只有升级才会踩到的坑', date: '2026-12-04T00:00:00Z' },
}

describe('updateSlice 状态机', () => {
  afterEach(() => vi.resetAllMocks())

  it('无新版 → upToDate，不挂红点', async () => {
    vi.mocked(fetchUpdate).mockResolvedValue(null)
    const store = makeStore()
    await store.dispatch(checkAppUpdate({ silent: true }))
    expect(store.getState().update.status).toBe('upToDate')
    expect(selectUpdateDot(store.getState())).toBe(false)
  })

  it('有新版 → available 并挂红点', async () => {
    vi.mocked(fetchUpdate).mockResolvedValue({ version: '9.9.9', body: 'x' })
    const store = makeStore()
    await store.dispatch(checkAppUpdate({ silent: true }))
    expect(store.getState().update.status).toBe('available')
    expect(selectUpdateDot(store.getState())).toBe(true)
  })

  it('开机自查失败 → 回到 idle，不显示错误（silent 口径）', async () => {
    vi.mocked(fetchUpdate).mockRejectedValue(new Error('network down'))
    const store = makeStore()
    await store.dispatch(checkAppUpdate({ silent: true }))
    expect(store.getState().update.status).toBe('idle')
    expect(store.getState().update.error).toBeUndefined()
  })

  it('用户主动检查失败 → error 态并带原文', async () => {
    vi.mocked(fetchUpdate).mockRejectedValue(new Error('signature verify failed'))
    const store = makeStore()
    await store.dispatch(checkAppUpdate({ silent: false }))
    expect(store.getState().update.status).toBe('error')
    expect(store.getState().update.error).toContain('signature verify failed')
  })

  it('稍后再说只压这一版，下一版重新催', async () => {
    vi.mocked(fetchUpdate).mockResolvedValue({ version: '9.9.9' })
    const store = makeStore()
    await store.dispatch(checkAppUpdate({ silent: true }))
    expect(selectUpdateDot(store.getState())).toBe(true)
    store.dispatch(dismissUpdate())
    expect(selectUpdateDot(store.getState())).toBe(false)
    // 同一版本再查一次，红点不该回来
    await store.dispatch(checkAppUpdate({ silent: true }))
    expect(selectUpdateDot(store.getState())).toBe(false)
    // 出了下一版，红点必须重新出现
    vi.mocked(fetchUpdate).mockResolvedValue({ version: '9.9.10' })
    await store.dispatch(checkAppUpdate({ silent: true }))
    expect(selectUpdateDot(store.getState())).toBe(true)
  })
})

describe('UpdateDialog 渲染', () => {
  let container: HTMLDivElement | null = null
  let root: Root | null = null

  function renderDialog(update: UpdateState) {
    const store = makeStore(update)
    container = document.createElement('div')
    document.body.appendChild(container)
    root = createRoot(container)
    act(() => {
      root!.render(
        <Provider store={store}>
          <AntdApp>
            <UpdateDialog open onOpenChange={() => {}} />
          </AntdApp>
        </Provider>,
      )
    })
  }

  function button(textRe: RegExp): HTMLButtonElement | undefined {
    return Array.from(document.querySelectorAll('button')).find((b) => textRe.test(b.textContent ?? '')) as
      | HTMLButtonElement
      | undefined
  }

  afterEach(() => {
    const r = root
    if (r) act(() => r.unmount())
    container?.remove()
    // antd Modal 走 portal，卸载后可能残留节点，逐个摘掉避免影响下一个用例的 querySelector
    document.body.querySelectorAll('div').forEach((n) => {
      if (n.parentElement === document.body) document.body.removeChild(n)
    })
    root = null
    container = null
    vi.resetAllMocks()
  })

  it('展示新版本号与更新说明', () => {
    renderDialog(AVAILABLE)
    const text = document.body.textContent ?? ''
    expect(text).toContain('v9.9.9')
    expect(text).toContain('修了某个只有升级才会踩到的坑')
    expect(button(/立即更新/)).toBeTruthy()
  })

  it('点立即更新会把下载进度接到进度条', async () => {
    vi.mocked(installUpdate).mockImplementation(async (onProgress) => {
      onProgress?.({ stage: 'downloading', pct: 42 })
    })
    renderDialog(AVAILABLE)
    await act(async () => {
      button(/立即更新/)!.click()
    })
    expect(installUpdate).toHaveBeenCalledTimes(1)
    const bar = document.querySelector('[role="progressbar"]')
    expect(bar?.getAttribute('aria-valuenow')).toBe('42')
  })

  it('安装失败时给出错误文案且按钮可重试', async () => {
    vi.mocked(installUpdate).mockRejectedValue(new Error('bad signature'))
    renderDialog(AVAILABLE)
    await act(async () => {
      button(/立即更新/)!.click()
    })
    expect(document.body.textContent ?? '').toContain('bad signature')
    const retry = button(/立即更新/)
    expect(retry?.disabled).toBe(false)
  })

  it('没有可安装版本时不渲染任何东西（避免空弹窗）', () => {
    renderDialog({ status: 'upToDate' })
    expect(document.querySelector('[role="progressbar"]')).toBeNull()
    expect(button(/立即更新/)).toBeUndefined()
  })
})
