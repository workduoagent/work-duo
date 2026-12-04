import { configureStore } from '@reduxjs/toolkit'
import themeReducer from './slices/themeSlice'
import updateReducer from './slices/updateSlice'

export const store = configureStore({
  reducer: {
    theme: themeReducer,
    update: updateReducer,
  },
})

export type RootState = ReturnType<typeof store.getState>
export type AppDispatch = typeof store.dispatch

export * from './hooks'
