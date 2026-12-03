/**
 * 向导步骤 1：基本信息。
 *
 * 字段对应 agent_info 的主干列：
 *  - 名称 / 唯一标识（留空或点「重新生成」由系统随机生成）/ 场景分类（scope='AGENT'）；
 *  - 智能体描述（纯文本简介）；
 *  - 人设与指令（system_prompt，走 Markdown 编辑器，编辑 / 预览双模式）；
 *  - 欢迎消息（welcome_message）；
 *  - 形象设计（Pixel Agent）：点击打开设计弹窗，保存时生成 PNG 快照写 logo
 *    （展示源）+ 结构化配置写 appearance（再编辑源）；未设计过时预览按场景预设渲染；
 *  - 行为策略卡片：启用 / 运行模式（四档，审批判据唯一来源）/ 沙箱 / 记忆模式 / 步骤失败时 /
 *    授权工程（M2，写 agent_project_ref——是「能进哪几个」的清单，不是「这次在哪个」）。
 *
 * 必填项（名称、唯一标识）标 *，并提供内联校验错误（errors / clearError 由向导下发）。
 */
import { useState } from 'react'
import { RefreshCw } from 'lucide-react'
import { Button, Checkbox, Field, FieldLabel, Input, Segmented, Switch } from '@/components/ui'
import { AppearanceModal, PixelAgent, generateAvatarByScenario } from '@/components/ui/pixel-agent'
import type { AgentProject, MemoryMode, PlanApprovalMode, RunMode } from '@/types/core'
import { ScenarioSelect } from '@/components/scenario'
import { MarkdownEditor } from '@/components/markdown/MarkdownEditor'
import { generateAgentIdentifier } from '@/core/mapper/agent-mapper'
import { RUN_MODE_LABELS, type AgentDraft } from '../draft'

export interface StepBasicProps {
  draft: AgentDraft
  patch: (part: Partial<AgentDraft>) => void
  /** 字段级校验错误（key: name / identifier），由向导下发 */
  errors?: Record<string, string>
  /** 清除某个字段的校验错误，输入时调用 */
  clearError?: (key: string) => void
  /** 全部工程档案（M2 授权工程候选，由向导加载） */
  projects?: AgentProject[]
}

export function StepBasic({ draft, patch, errors, clearError, projects = [] }: StepBasicProps) {
  const [designerOpen, setDesignerOpen] = useState(false)
  // 预览 / 弹窗初始配置：优先草稿已保存的 appearance（再编辑源），
  // 否则按场景预设 + identifier 稳定生成（同一智能体可复现）
  const previewAppearance = draft.appearance ?? generateAvatarByScenario(draft.scenario, draft.identifier)
  // 仅历史 logo（从未用形象设计生成过）：保存形象将覆盖原头像，需提示
  const overrideHint = Boolean(draft.logo) && !draft.appearance

  return (
    <div className="agent-wizard__form">
      {/* 身份：头像 + 名称 / 标识，宽屏并排，窄屏堆叠 */}
      <section className="agent-wizard__identity">
        <Field className="agent-wizard__identity-avatar">
          <FieldLabel>形象</FieldLabel>
          <div
            className="agent-wizard__logo-preview"
            role="button"
            tabIndex={0}
            title="点击进入形象设计"
            onClick={() => setDesignerOpen(true)}
            onKeyDown={(e) => {
              if (e.key === 'Enter' || e.key === ' ') {
                e.preventDefault()
                setDesignerOpen(true)
              }
            }}
          >
            {draft.logo ? (
              <img src={draft.logo} alt="形象预览" className="agent-wizard__logo-img" />
            ) : (
              <PixelAgent appearance={previewAppearance} size={96} motion={false} />
            )}
          </div>
          <span className="agent-wizard__hint">
            {overrideHint
              ? '当前为历史头像；保存形象后将生成像素快照替换它'
              : '点击进入形象设计，捏一个专属像素小人'}
          </span>
          <AppearanceModal
            open={designerOpen}
            initial={previewAppearance}
            scenario={draft.scenario}
            seed={draft.identifier}
            onCancel={() => setDesignerOpen(false)}
            onSave={(cfg, logo) => {
              patch({ logo, appearance: cfg })
              setDesignerOpen(false)
            }}
          />
        </Field>

        <div className="agent-wizard__identity-fields">
          <Field>
            <FieldLabel htmlFor="agent-name">
              智能体名称<span className="mfm__required">*</span>
            </FieldLabel>
            <Input
              id="agent-name"
              value={draft.name}
              placeholder="如：合同审查助手"
              autoComplete="off"
              status={errors?.name ? 'error' : undefined}
              onChange={(e) => {
                patch({ name: e.target.value })
                clearError?.('name')
              }}
            />
            {errors?.name && <div className="agent-wizard__error">{errors.name}</div>}
          </Field>

          <Field>
            <FieldLabel htmlFor="agent-identifier">
              唯一标识<span className="mfm__required">*</span>
            </FieldLabel>
            <div className="agent-wizard__identifier">
              <Input
                id="agent-identifier"
                value={draft.identifier}
                placeholder="留空将随机生成"
                autoComplete="off"
                status={errors?.identifier ? 'error' : undefined}
                suffix={
                  <Button
                    variant="ghost"
                    size="sm"
                    icon={<RefreshCw size={14} />}
                    title="重新生成"
                    onClick={() => patch({ identifier: generateAgentIdentifier() })}
                  />
                }
                onChange={(e) => {
                  patch({ identifier: e.target.value })
                  clearError?.('identifier')
                }}
              />
            </div>
            {errors?.identifier && <div className="agent-wizard__error">{errors.identifier}</div>}
          </Field>

          <Field>
            <FieldLabel>应用场景</FieldLabel>
            <ScenarioSelect
              scope="AGENT"
              value={draft.scenario}
              onChange={(v) => patch({ scenario: v ?? undefined })}
              placeholder="选择或搜索分类，可回车新建"
            />
          </Field>

          <Field>
            <FieldLabel htmlFor="agent-welcome">欢迎消息</FieldLabel>
            <Input
              id="agent-welcome"
              value={draft.welcomeMessage ?? ''}
              placeholder="会话开始时智能体说的第一句话"
              autoComplete="off"
              onChange={(e) => patch({ welcomeMessage: e.target.value })}
            />
          </Field>
        </div>
      </section>

      {/* 行为策略：开关 / 分段统一成选项卡片，标题横排、永不竖挤 */}
      <section className="agent-wizard__options">
        <div className="agent-wizard__option-card">
          <div className="agent-wizard__option-head">
            <Switch
              size="small"
              checked={draft.isActive}
              onChange={(v) => patch({ isActive: v })}
            />
            <span className="agent-wizard__option-title">启用该智能体</span>
          </div>
          <p className="agent-wizard__option-hint">关闭后不可调试、不可被调度</p>
        </div>

        <div className="agent-wizard__option-card agent-wizard__option-card--wide">
          <div className="agent-wizard__option-head">
            <span className="agent-wizard__option-title">运行模式</span>
          </div>
          <Segmented
            size="small"
            block
            value={draft.runMode}
            onChange={(v) => patch({ runMode: v as RunMode })}
            options={(Object.keys(RUN_MODE_LABELS) as RunMode[]).map((m) => ({
              label: RUN_MODE_LABELS[m],
              value: m,
            }))}
          />
          <p className="agent-wizard__option-hint">
            判据只有一条：副作用越没越出工作区。只读规划＝只许查看与检索，写类动作一律拒绝；
            受控执行（默认）＝读与工作区内写直接干，命令/越界写/出网要点头；
            工作区自治＝再放行命令与脚本，出网与远程机器仍要点头；
            完全权限＝全放行但逐条留痕。高风险任务无论选哪档都最宽只到受控执行。
          </p>
        </div>

        <div className="agent-wizard__option-card">
          <div className="agent-wizard__option-head">
            <Switch
              size="small"
              checked={draft.allowSandbox}
              onChange={(v) => patch({ allowSandbox: v })}
            />
            <span className="agent-wizard__option-title">允许使用沙箱环境</span>
          </div>
          <p className="agent-wizard__option-hint">
            开启后可在对话中调用沙箱运行代码 / 脚本（默认开启）
          </p>
        </div>

        <div className="agent-wizard__option-card agent-wizard__option-card--wide">
          <div className="agent-wizard__option-head">
            <span className="agent-wizard__option-title">记忆模式</span>
          </div>
          <Segmented
            size="small"
            block
            value={draft.memoryMode}
            onChange={(v) => patch({ memoryMode: v as MemoryMode })}
            options={[
              { label: '关闭', value: 'off' },
              { label: '主动', value: 'active' },
              { label: '强制', value: 'forced' },
            ]}
          />
          <p className="agent-wizard__option-hint">
            关闭＝不记忆；主动＝模型在对话中自主沉淀可复用信息；强制＝每次任务结束引擎必沉淀（确定性，不依赖模型是否主动调用）
          </p>
        </div>

        <div className="agent-wizard__option-card agent-wizard__option-card--wide">
          <div className="agent-wizard__option-head">
            <span className="agent-wizard__option-title">步骤失败时</span>
          </div>
          <Segmented
            size="small"
            block
            value={draft.planAutoApproveMode}
            onChange={(v) => patch({ planAutoApproveMode: v as PlanApprovalMode })}
            options={[
              { label: '停下来问我', value: 'always' },
              { label: '自动接管重试', value: 'never' },
            ]}
          />
          <p className="agent-wizard__option-hint">
            这一档只管失败，不管危不危险——要不要点头由上面的「运行模式」决定。
            停下来问我＝步骤失败后挂起，由你选重试／跳过／改计划；
            自动接管重试＝失败不打断，带诊断回灌让智能体自己修，同因再失败或达上限才跳过（无人值守任务用这档）。
          </p>
        </div>

        {/* 授权工程（M2，agent_project_ref）：清单语义，不是本次绑定——两者混淆会让一次运行写脏别的仓库 */}
        <div className="agent-wizard__option-card agent-wizard__option-card--wide">
          <div className="agent-wizard__option-head">
            <span className="agent-wizard__option-title">授权工程</span>
            <span className="agent-wizard__hint">
              {draft.projectIds.length ? `已授权 ${draft.projectIds.length} 个` : '未限定'}
            </span>
          </div>
          {projects.length === 0 ? (
            <p className="agent-wizard__option-hint">
              还没有工程档案。工程是在对话页选工作目录时自动建档的，先建一个再回来勾选。
            </p>
          ) : (
            <div className="agent-wizard__project-refs">
              {projects.map((p) => {
                const checked = draft.projectIds.includes(p.id)
                return (
                  <label key={p.id} className={`agent-wizard__project-ref${checked ? ' is-checked' : ''}`}>
                    <Checkbox
                      checked={checked}
                      onChange={() =>
                        patch({
                          projectIds: checked
                            ? draft.projectIds.filter((x) => x !== p.id)
                            : [...draft.projectIds, p.id],
                        })
                      }
                    />
                    <span className="agent-wizard__project-ref-name">{p.name}</span>
                    <code className="agent-wizard__project-ref-path">{p.rootPath}</code>
                  </label>
                )
              })}
            </div>
          )}
          <p className="agent-wizard__option-hint">
            这里勾的是「这个角色能进哪几个工程」的清单，不是「这次在哪个工程跑」——后者由对话页选的目录决定，
            运行记录里两条都留。一个都不勾＝不限定（存量角色的默认，行为与升级前完全一致）。
          </p>
        </div>
      </section>

      <Field className="agent-wizard__span-full">
        <FieldLabel htmlFor="agent-desc">智能体描述</FieldLabel>
        <Input.TextArea
          id="agent-desc"
          value={draft.description ?? ''}
          placeholder="一句话说明这个智能体是做什么的"
          autoComplete="off"
          rows={2}
          autoSize={{ minRows: 2, maxRows: 5 }}
          onChange={(e) => patch({ description: e.target.value })}
        />
      </Field>

      <Field className="agent-wizard__span-full">
        <FieldLabel>人设与指令（system_prompt）</FieldLabel>
        <MarkdownEditor
          value={draft.systemPrompt ?? ''}
          onChange={(v) => patch({ systemPrompt: v })}
          height={300}
          placeholder="用 Markdown 描述智能体的人设、职责边界与回答规范…"
        />
      </Field>
    </div>
  )
}
