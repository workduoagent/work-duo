import { useState } from 'react'
import { MarkdownRenderer } from '@/components/markdown/MarkdownRenderer'
import { Button, LongTaskProgress, Modal, useLongTask } from '@/components/ui'
import { useNotify } from '@/components/ui/notify'
import { installUpdate } from '@/core/update'
import { useAppDispatch, useAppSelector } from '@/core/store'
import { dismissUpdate } from '@/core/store/slices/updateSlice'
import './UpdateDialog.scss'

export interface UpdateDialogProps {
  open: boolean
  onOpenChange: (open: boolean) => void
}

/**
 * 更新弹窗：展示新版本号 + Release 正文 + 「立即更新」带进度条。
 *
 * 两条口径值得说明：
 *  - 下载中不允许关闭（X / Esc 一并挡掉）：半途关掉 install 流程会让已解包的
 *    临时文件留在磁盘上，且用户以为更新已生效。失败后按钮恢复可点，那时才允许关。
 *  - 「稍后再说」只压当前版本（记 dismissedVersion），下次发布新版本红点会重新出现；
 *    压掉的只是红点，从「关于我们」仍能主动打开。
 */
export function UpdateDialog({ open, onOpenChange }: UpdateDialogProps) {
  const dispatch = useAppDispatch()
  const { message } = useNotify()
  const available = useAppSelector((s) => s.update.available)
  const task = useLongTask()
  const [installing, setInstalling] = useState(false)

  if (!available) return null

  const onInstall = async () => {
    setInstalling(true)
    task.start('正在准备下载…')
    try {
      await installUpdate(({ stage, pct }) => {
        if (stage === 'installing') {
          task.finish('安装完成，正在重启应用…')
          return
        }
        // 服务端未回 contentLength 时 pct 为 0，用缓动给出「仍在进行」的感知
        if (pct > 0) task.step(pct, `正在下载更新… ${pct}%`)
        else task.easeTo(70, '正在下载更新…')
      })
    } catch (e) {
      const text = e instanceof Error ? e.message : String(e)
      task.fail(`更新失败：${text}`)
      message.error('更新未完成，可稍后重试')
      setInstalling(false)
    }
  }

  const close = () => {
    if (installing) return
    onOpenChange(false)
  }

  const dateText = available.date
    ? new Date(available.date).toLocaleDateString('zh-CN', { year: 'numeric', month: '2-digit', day: '2-digit' })
    : ''

  return (
    <Modal
      open={open}
      onOpenChange={onOpenChange}
      onCancel={close}
      title={`发现新版本 v${available.version}`}
      width={560}
      footer={
        <div className="app-update-dialog__footer">
          <Button variant="outline" disabled={installing} onClick={() => {
            dispatch(dismissUpdate())
            close()
          }}>
            稍后再说
          </Button>
          <Button variant="solid" loading={installing} onClick={onInstall}>
            {installing ? '更新中' : '立即更新'}
          </Button>
        </div>
      }
    >
      <div className="app-update-dialog">
        <div className="app-update-dialog__meta">
          <span>v{available.version}</span>
          {dateText && <span className="app-update-dialog__date">{dateText}</span>}
        </div>

        <div className="app-update-dialog__notes">
          {available.body?.trim() ? (
            <MarkdownRenderer content={available.body} />
          ) : (
            <span className="app-update-dialog__empty">发布方未填写更新说明。</span>
          )}
        </div>

        {(task.msg || task.error) && (
          <div className="app-update-dialog__progress">
            <LongTaskProgress pct={task.pct} msg={task.msg} error={task.error} />
          </div>
        )}
      </div>
    </Modal>
  )
}
