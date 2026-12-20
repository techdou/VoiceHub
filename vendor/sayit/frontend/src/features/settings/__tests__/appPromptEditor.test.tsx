import { act } from 'react'
import { createRoot } from 'react-dom/client'
import { expect, it, vi } from 'vitest'
import AppPromptRulesSection from '../AppPromptRulesSection'

vi.mock('@/i18n/useT', () => ({ useT: () => (key: string) => key }))

it('编辑应用规则时保留输入中的空格和分隔符，保存时才规范化进程名', async () => {
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true)
  const host = document.createElement('div')
  const root = createRoot(host)
  const save = vi.fn()
  const rule = {
    id: 'custom', appId: 'custom', name: 'Example', enabled: true,
    promptAppend: '', matcher: { processNames: ['old.exe'] },
  }
  try {
    act(() => root.render(<AppPromptRulesSection presets={[]} rules={[rule]}
      onSaveRule={save} onToggleRule={vi.fn()} onMoveRule={vi.fn()}
      onResetRule={vi.fn()} onCreateRule={vi.fn()} onDeleteRule={vi.fn()} />))
    act(() => Array.from(host.querySelectorAll('p')).find(p => p.textContent === rule.name)!.click())
    const input = host.querySelector('textarea')!
    const setter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')!.set!
    for (const raw of ['DSH ', 'DSH Next.exe，', 'DSH Next.exe，Browser.exe']) {
      act(() => {
        setter.call(input, raw)
        input.dispatchEvent(new Event('input', { bubbles: true }))
      })
      expect(input.value).toBe(raw)
    }
    await act(async () => {
      Array.from(host.querySelectorAll('button')).find(b => b.textContent === 'appPrompt.saveRule')!.click()
    })
    expect(save.mock.calls[0][0].matcher.processNames).toEqual(['DSH Next.exe', 'Browser.exe'])
  } finally {
    act(() => root.unmount())
    vi.unstubAllGlobals()
  }
})
