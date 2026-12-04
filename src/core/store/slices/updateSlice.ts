import { createAsyncThunk, createSlice } from '@reduxjs/toolkit'
import { fetchUpdate, type UpdateMeta } from '@/core/update'

/**
 * 应用更新状态（供顶栏红点与「关于我们」共用）。
 *
 * 只放可序列化字段：`Update` 实例带方法，留在 `@/core/update` 模块内暂存。
 */
export type UpdateStatus = 'idle' | 'checking' | 'available' | 'upToDate' | 'error'

export interface UpdateState {
  status: UpdateStatus
  /** 检查到的新版本（含更新说明正文） */
  available?: UpdateMeta
  /** 检查失败原因；仅用户主动检查时写入 */
  error?: string
  /** 用户点过「稍后再说」的版本号：同一版本不再催红点，出下一版重新催 */
  dismissedVersion?: string
}

const initialState: UpdateState = { status: 'idle' }

export interface CheckArg {
  /**
   * 开机自查用 silent=true：网络不通是常态（离线/内网），此时既不弹错误也不留 error 态，
   * 否则用户一进应用就看到「检查更新失败」——他没点过任何东西。
   */
  silent?: boolean
}

const errText = (e: unknown) => (e instanceof Error ? e.message : String(e))

export const checkAppUpdate = createAsyncThunk<
  UpdateMeta | null,
  CheckArg,
  { rejectValue: { silent: boolean; message: string } }
>(
  'update/check',
  async ({ silent = false } = {}, { rejectWithValue }) => {
    try {
      return await fetchUpdate()
    } catch (e) {
      return rejectWithValue({ silent, message: errText(e) })
    }
  },
)

const updateSlice = createSlice({
  name: 'update',
  initialState,
  reducers: {
    dismissUpdate(state) {
      if (state.available) state.dismissedVersion = state.available.version
    },
    clearUpdate(state) {
      state.status = 'idle'
      state.error = undefined
    },
  },
  extraReducers: (b) => {
    b.addCase(checkAppUpdate.pending, (state) => {
      state.status = 'checking'
      state.error = undefined
    })
    b.addCase(checkAppUpdate.fulfilled, (state, action) => {
      if (action.payload) {
        state.status = 'available'
        state.available = action.payload
      } else {
        state.status = 'upToDate'
        state.available = undefined
      }
    })
    b.addCase(checkAppUpdate.rejected, (state, action) => {
      const { silent, message } = (action.payload ?? { silent: true, message: '' }) as {
        silent: boolean
        message: string
      }
      if (silent) {
        state.status = 'idle'
        return
      }
      state.status = 'error'
      state.error = message
    })
  },
})

export const { dismissUpdate, clearUpdate } = updateSlice.actions

/** 顶栏红点判据：有新版且该版本没被「稍后再说」压掉。 */
export const selectUpdateDot = (s: { update: UpdateState }) =>
  s.update.status === 'available' && s.update.available?.version !== s.update.dismissedVersion

export default updateSlice.reducer
