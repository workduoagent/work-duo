import { useEffect, useState } from 'react'
import { Info, Mail, BookOpen, GitBranch, Download, RefreshCw } from 'lucide-react'
import { Button } from '@/components/ui'
import { useNotify } from '@/components/ui/notify'
import { UpdateDialog } from '@/components/update/UpdateDialog'
import { SettingItem } from './SettingItem'
import { APP_VERSION, isTauri } from '@/core/config'
import { useAppDispatch, useAppSelector } from '@/core/store'
import { checkAppUpdate } from '@/core/store/slices/updateSlice'

// TODO: 接入真实地址后替换（留空则在点击时提示「敬请期待」，不跳转死链）。
const FEEDBACK_URL = ''
const HELP_URL = ''

function openExternal(url: string, label: string, msg: { info: (content: string) => void }) {
  if (!url) {
    msg.info(`${label}：敬请期待`)
    return
  }
  window.open(url, '_blank', 'noopener,noreferrer')
}

/** 关于我们分区：当前版本 / 意见反馈 / 帮助文档。 */
export function AboutPanel() {
  const { message } = useNotify()
  const [version, setVersion] = useState(APP_VERSION)

  useEffect(() => {
    let alive = true
    import('@tauri-apps/api/app')
      .then(({ getVersion }) => getVersion())
      .then((v) => alive && setVersion(v))
      .catch(() => {})
    return () => {
      alive = false
    }
  }, [])

  const dispatch = useAppDispatch()
  const status = useAppSelector((s) => s.update.status)
  const availableVersion = useAppSelector((s) => s.update.available?.version)
  const updateError = useAppSelector((s) => s.update.error)
  const [updateOpen, setUpdateOpen] = useState(false)

  // 文案直接落在描述行，用户不用点第二次才知道结果；error 原文也摊开（多为网络/签名问题，需要能自查）
  const updateHint = !isTauri
    ? '浏览器降级模式不支持更新检查，请在桌面端使用。'
    : status === 'checking'
      ? '正在检查更新…'
      : status === 'available'
        ? `发现新版本 v${availableVersion}，可查看更新说明并安装。`
        : status === 'upToDate'
          ? '已是最新版本。'
          : status === 'error'
            ? `检查失败：${updateError || '未知错误'}`
            : '启动时会自动检查一次，也可以手动检查。'

  const onUpdate = () => {
    if (availableVersion) {
      setUpdateOpen(true)
      return
    }
    void dispatch(checkAppUpdate({ silent: false }))
  }

  return (
    <div className="set-section">
      <h3 className="set-section__title">产品信息</h3>

      <SettingItem
        title={<span className="set-item__title-inline"><span className="set-item__title-icon"><Info size={15} /></span>当前版本</span>}
        description="Work Duo 本地客户端。"
        control={<code className="set-about-version">v{version}</code>}
      />

      <SettingItem
        title={<span className="set-item__title-inline"><span className="set-item__title-icon"><Download size={15} /></span>版本更新</span>}
        description={updateHint}
        control={
          <Button
            variant="soft"
            size="sm"
            disabled={!isTauri}
            loading={status === 'checking'}
            onClick={onUpdate}
          >
            {availableVersion ? <Download size={14} /> : <RefreshCw size={14} />}
            {availableVersion ? '查看更新' : status === 'error' ? '重试' : '检查更新'}
          </Button>
        }
      />

      <SettingItem
        title={<span className="set-item__title-inline"><span className="set-item__title-icon"><Mail size={15} /></span>意见反馈</span>}
        description="遇到问题时，欢迎提交反馈帮助我们改进。"
        control={
          <Button variant="soft" size="sm" onClick={() => openExternal(FEEDBACK_URL, '意见反馈', message)}>
            <Mail size={14} />
            提交反馈
          </Button>
        }
      />

      <SettingItem
        title={<span className="set-item__title-inline"><span className="set-item__title-icon"><BookOpen size={15} /></span>帮助文档</span>}
        description="查看使用指南、常见问题与最佳实践。"
        control={
          <Button variant="soft" size="sm" onClick={() => openExternal(HELP_URL, '帮助文档', message)}>
            <BookOpen size={14} />
            查看文档
          </Button>
        }
      />

      <SettingItem
        title={<span className="set-item__title-inline"><span className="set-item__title-icon"><GitBranch size={15} /></span>开源仓库</span>}
        description="了解项目动态与更新日志。"
        control={
          <Button variant="soft" size="sm" onClick={() => openExternal('', '开源仓库', message)}>
            <GitBranch size={14} />
            前往仓库
          </Button>
        }
      />

      <UpdateDialog open={updateOpen} onOpenChange={setUpdateOpen} />
    </div>
  )
}
