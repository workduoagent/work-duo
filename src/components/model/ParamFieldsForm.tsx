/**
 * 分类参数动态表单（受控组件，两处共用）。
 *
 * 依据 src/components/model/paramFields.ts 的字段描述渲染控件，
 * 消费方：
 *  - LLM 模块 ModelFormModal（className 沿用 mfm__param-grid）；
 *  - 智能体向导「步骤2 选择模型」（className 用 agent-wizard 自己的网格类）。
 *
 * 用法：
 *   <ParamFieldsForm
 *     category="text"
 *     values={llmConfig}
 *     onChange={(key, v) => setParam(key, v)}
 *     className="xxx__param-grid"
 *     fullWidthClassName="xxx__span-2"
 *     protocol="anthropic"        // 有协议语义的分类才传（§5.4 置灰判据）
 *     thinkingEnabled={false}     // 开深度推理时温度类字段保持默认
 *   />
 *
 * 置灰判据不在本组件里写协议分支，统一走 paramFields.ts::paramDisabledReason（数据驱动，
 * 两处消费方共用同一个判定函数）。
 */
import { Field, FieldLabel, Input, InputNumber, Select, Slider, Switch } from '@/components/ui'
import { getParamFields, paramDisabledReason } from './paramFields'
import type { ApiProtocol } from '@/core/file/model-file'
import './ParamFieldsForm.scss'

export interface ParamFieldsFormProps {
  /** 模型大类（text / multimodal / stt / tts / embedding / rerank） */
  category: string
  /** 当前参数值（对应 ModelConfig[category] 或 agent_info 的 *_config 副本） */
  values: Record<string, unknown>
  /** 单个字段变更回调 */
  onChange: (key: string, value: unknown) => void
  /** 网格容器附加类名（沿用调用方 scss，保证两处视觉各自对齐） */
  className?: string
  /** 跨整行字段（textarea）附加类名 */
  fullWidthClassName?: string
  /**
   * 该模型走的接口协议（方案 §5.4）。不传 = 该分类没有协议语义（向量/重排/语音等），
   * 此时不做任何协议置灰。
   */
  protocol?: ApiProtocol
  /** 深度推理（thinking / reasoning）是否开启——开启后温度类字段必须保持默认。 */
  thinkingEnabled?: boolean
}

function cx(...parts: Array<string | undefined | false>): string {
  return parts.filter(Boolean).join(' ')
}

export function ParamFieldsForm({
  category,
  values,
  onChange,
  className,
  fullWidthClassName,
  protocol,
  thinkingEnabled,
}: ParamFieldsFormProps) {
  const fields = getParamFields(category)
  if (fields.length === 0) return null

  return (
    <div className={cx('param-fields', className)}>
      {fields.map((def) => {
        const value = values[def.key]
        const reason = paramDisabledReason(def, protocol, thinkingEnabled)
        const label = (protocol && def.labelFor?.[protocol]) || def.label
        const hint = (protocol && def.hintFor?.[protocol]) || def.hint

        const control = (
          <>
            {def.control === 'slider' && typeof value === 'number' && (
              <div className="param-fields__slider">
                <Slider
                  value={value}
                  min={def.min}
                  max={def.max}
                  step={def.step ?? 0.01}
                  disabled={!!reason}
                  onChange={(v) => onChange(def.key, v)}
                />
                <span className="param-fields__slider-value">{value}</span>
              </div>
            )}

            {def.control === 'number' && (
              <InputNumber
                className="param-fields__input-number"
                value={typeof value === 'number' ? value : undefined}
                min={def.min}
                max={def.max}
                step={def.step ?? 1}
                disabled={!!reason}
                onChange={(v) => onChange(def.key, v ?? 0)}
              />
            )}

            {def.control === 'switch' && (
              <div className="param-fields__control-wrapper">
                <Switch checked={value === true} disabled={!!reason} onChange={(v) => onChange(def.key, v)} />
              </div>
            )}

            {def.control === 'select' && (
              <Select
                value={value as string}
                options={def.options as never}
                disabled={!!reason}
                onChange={(v) => onChange(def.key, v)}
              />
            )}

            {def.control === 'checkbox' && (
              <Select
                mode="multiple"
                value={(value as string[]) ?? []}
                options={def.options as never}
                placeholder="选择支持的输入模态"
                disabled={!!reason}
                onChange={(v) => onChange(def.key, v)}
              />
            )}

            {def.control === 'text' && (
              <Input
                value={(value as string) ?? ''}
                placeholder={def.hint}
                autoComplete="off"
                disabled={!!reason}
                onChange={(e) => onChange(def.key, e.target.value)}
              />
            )}

            {def.control === 'textarea' && (
              <Input.TextArea
                rows={2}
                value={(value as string) ?? ''}
                autoComplete="off"
                disabled={!!reason}
                onChange={(e) => onChange(def.key, e.target.value)}
              />
            )}
          </>
        )

        return (
          <Field
            key={def.key}
            className={def.control === 'textarea' ? fullWidthClassName : undefined}
          >
            <FieldLabel>
              {label}
              {hint && <span className="param-fields__hint">（{hint}）</span>}
            </FieldLabel>
            {reason ? (
              <div className="param-fields__with-note">
                {control}
                {/* 置灰必须点名原因，否则用户以为是控件坏了（§5.4 右侧文案） */}
                <span className="param-fields__note">{reason}</span>
              </div>
            ) : (
              control
            )}
          </Field>
        )
      })}
    </div>
  )
}
