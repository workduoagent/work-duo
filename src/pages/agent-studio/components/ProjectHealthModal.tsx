/**
 * 工程活体检查设置（T2「让工程自己说怎么算活着」）。
 *
 * 这里写的每一条，都会在**该工程下的运行收尾时由引擎执行**（构建 / 测试 / 静态检查）。
 * 任一不通过，那次运行就记 `failed / 活体检查未通过`，而不是"跑完了 = 干成了"。
 *
 * 三条必须说清给用户的口径（组件里的文案与代码行为一一对应，别写做不到的事）：
 *  - 命令的工作目录固定是**工程根**，不能指定别的目录；
 *  - 这些命令**不再逐次弹审批**——它们由用户在这里显式写下，等价预授权白名单；
 *    但命令原文与结果会逐条落进运行记录，跑过什么一律可查；
 *  - 执行走的是与 `native__execute_command` **同一条边界规则**，
 *    写了越界路径（`..` / 别的盘符 / UNC）会被拒跑并记为未通过，不是被静默忽略。
 */
import { useEffect, useState } from 'react'
import { Plus, Trash2 } from 'lucide-react'
import { Button, Field, FieldLabel, Input, Modal, Select } from '@/components/ui'
import { useNotify } from '@/components/ui/notify'
import { getProject, updateProject } from '@/core/mapper/agent-project-mapper'
import type { AgentProject, HealthCheck } from '@/types/core'
import './project-health.scss'

const KIND_OPTIONS = [
  { label: '构建', value: 'build' },
  { label: '测试', value: 'test' },
  { label: '静态检查', value: 'lint' },
  { label: '其它', value: 'custom' },
]

const DEFAULT_TIMEOUT = 600
const MAX_TIMEOUT = 1800

export interface ProjectHealthModalProps {
  /** 目标工程（只需 id/name/rootPath，其余字段由本组件按 id 现读，避免树分组里的旧值） */
  project: Pick<AgentProject, 'id' | 'name' | 'rootPath'> | null
  open: boolean
  onOpenChange: (open: boolean) => void
  /** 保存成功后通知父层刷新工程列表 */
  onSaved?: () => void
}

export function ProjectHealthModal({ project, open, onOpenChange, onSaved }: ProjectHealthModalProps) {
  const { message } = useNotify()
  const [rows, setRows] = useState<HealthCheck[]>([])
  const [loading, setLoading] = useState(false)
  const [saving, setSaving] = useState(false)

  // 每次打开都按 id 现读一遍：侧栏的树分组只带 id/name/rootPath，
  // 拿它当数据源会让"已保存的检查"在第二次打开时看起来是空的。
  useEffect(() => {
    if (!open || !project?.id) return
    let alive = true
    setLoading(true)
    void (async () => {
      try {
        const p = await getProject(project.id)
        if (alive) setRows((p?.healthChecks ?? []).map((c) => ({ ...c })))
      } catch (e) {
        if (alive) message.error(`读取活体检查失败：${e instanceof Error ? e.message : String(e)}`)
      } finally {
        if (alive) setLoading(false)
      }
    })()
    return () => {
      alive = false
    }
  }, [open, project, message])

  function patchRow(idx: number, part: Partial<HealthCheck>) {
    setRows((list) => list.map((r, i) => (i === idx ? { ...r, ...part } : r)))
  }

  function addRow() {
    setRows((list) => [...list, { kind: 'test', name: '', command: '' }])
  }

  function removeRow(idx: number) {
    setRows((list) => list.filter((_, i) => i !== idx))
  }

  async function save() {
    if (!project?.id) return
    // 空命令的行直接丢弃：留一行没命令的声明，只会让用户以为"我配过检查了"
    const cleaned: HealthCheck[] = rows
      .filter((r) => r.command.trim())
      .map((r) => ({
        kind: r.kind || 'custom',
        name: r.name.trim(),
        command: r.command.trim(),
        timeoutSec: r.timeoutSec && r.timeoutSec > 0 ? Math.min(r.timeoutSec, MAX_TIMEOUT) : undefined,
      }))
    setSaving(true)
    try {
      await updateProject(project.id, { healthChecks: cleaned })
      message.success(
        cleaned.length
          ? `已保存 ${cleaned.length} 条活体检查，该工程下的每次运行收尾都会执行`
          : '已清空活体检查（该工程的运行不再做收尾体检）',
      )
      onSaved?.()
      onOpenChange(false)
    } catch (e) {
      message.error(`保存失败：${e instanceof Error ? e.message : String(e)}`)
    } finally {
      setSaving(false)
    }
  }

  return (
    <Modal
      open={open}
      onOpenChange={onOpenChange}
      width={760}
      title={`活体检查 · ${project?.name ?? ''}`}
      footer={
        <>
          <Button onClick={() => onOpenChange(false)}>取消</Button>
          <Button type="primary" loading={saving} disabled={loading} onClick={() => void save()}>
            保存
          </Button>
        </>
      }
    >
      <p className="project-health__note">
        这些命令在<b>该工程下的每次运行收尾</b>时由引擎执行，工作目录固定为工程根：
        <code>{project?.rootPath || '（未读取到根目录）'}</code>
        。任一不通过，那次运行记为「活体检查未通过」而不是"成功"。
      </p>
      <p className="project-health__note project-health__note--warn">
        命令是你在这里显式写下的，执行时<b>不再逐条弹审批</b>；跑了什么命令、退出码、失败到哪个文件哪一行，
        都会逐条落进运行记录可回查。越出工程边界的路径（<code>..</code> / 其它盘符 / UNC）会被拒跑并记为未通过。
      </p>

      {rows.length === 0 && !loading && (
        <p className="project-health__empty">
          还没有声明。没声明的工程运行行为与升级前完全一致——不会多跑任何东西，也不会因此变绿或变红。
        </p>
      )}

      <ul className="project-health__list">
        {rows.map((r, idx) => (
          <li key={idx} className="project-health__row">
            <div className="project-health__row-head">
              <Select
                size="small"
                value={r.kind}
                options={KIND_OPTIONS}
                onChange={(v) => patchRow(idx, { kind: String(v) })}
                style={{ width: 110 }}
              />
              <Input
                size="small"
                value={r.name}
                placeholder={`名称（留空自动记为 ${r.kind} #${idx + 1}）`}
                onChange={(e) => patchRow(idx, { name: e.target.value })}
                style={{ flex: '1 1 auto', minWidth: 0 }}
              />
              <Input
                size="small"
                type="number"
                min={1}
                max={MAX_TIMEOUT}
                value={r.timeoutSec ?? ''}
                placeholder={`超时秒（默认 ${DEFAULT_TIMEOUT}，上限 ${MAX_TIMEOUT}）`}
                onChange={(e) =>
                  patchRow(idx, { timeoutSec: e.target.value ? Number(e.target.value) : undefined })
                }
                style={{ width: 120 }}
              />
              <Button variant="ghost" size="sm" title="删除这条" onClick={() => removeRow(idx)}>
                <Trash2 size={14} />
              </Button>
            </div>
            <Field className="project-health__cmd">
              <FieldLabel htmlFor={`health-cmd-${idx}`}>命令</FieldLabel>
              <Input
                id={`health-cmd-${idx}`}
                value={r.command}
                placeholder={
                  r.kind === 'build'
                    ? 'cargo build'
                    : r.kind === 'test'
                      ? 'npx vitest run'
                      : r.kind === 'lint'
                        ? 'cargo clippy -- -D warnings'
                        : 'npm run typecheck'
                }
                autoComplete="off"
                onChange={(e) => patchRow(idx, { command: e.target.value })}
                style={{ fontFamily: 'var(--font-mono, monospace)' }}
              />
            </Field>
          </li>
        ))}
      </ul>

      <Button variant="soft" size="sm" onClick={addRow}>
        <Plus size={14} />
        添加一条检查
      </Button>
    </Modal>
  )
}
