import { describe, expect, it } from 'vitest'
import {
  formatProcessNamesInput,
  parseProcessNamesInput,
} from '../appPromptRules'

describe('parseProcessNamesInput', () => {
  it('不按空格拆分，保留带空格的进程名', () => {
    expect(parseProcessNamesInput('DSH Next.exe')).toEqual(['DSH Next.exe'])
    expect(parseProcessNamesInput('  DSH Next.exe  ')).toEqual(['DSH Next.exe'])
  })

  it('支持英文逗号和中文逗号分隔', () => {
    expect(parseProcessNamesInput('DSH Next.exe,feishu.exe')).toEqual(['DSH Next.exe', 'feishu.exe'])
    expect(parseProcessNamesInput('DSH Next.exe，feishu.exe')).toEqual(['DSH Next.exe', 'feishu.exe'])
    expect(parseProcessNamesInput(' DSH Next.exe , feishu.exe ')).toEqual(['DSH Next.exe', 'feishu.exe'])
  })

  it('支持换行分隔（含 CRLF 和单独 CR）', () => {
    expect(parseProcessNamesInput('DSH Next.exe\nfeishu.exe')).toEqual(['DSH Next.exe', 'feishu.exe'])
    expect(parseProcessNamesInput('DSH Next.exe\r\nfeishu.exe\r\n')).toEqual(['DSH Next.exe', 'feishu.exe'])
    expect(parseProcessNamesInput('DSH Next.exe\rfeishu.exe')).toEqual(['DSH Next.exe', 'feishu.exe'])
  })

  it('混合分隔符、空项和首尾空白都正确清理', () => {
    expect(parseProcessNamesInput(', DSH Next.exe ,, feishu.exe，\n  notepad.exe  \n')).toEqual([
      'DSH Next.exe',
      'feishu.exe',
      'notepad.exe',
    ])
    expect(parseProcessNamesInput('   \n，,  ')).toEqual([])
  })

  it('按首次出现顺序去重', () => {
    expect(parseProcessNamesInput('a.exe, DSH Next.exe, a.exe, DSH Next.exe, b.exe')).toEqual([
      'a.exe',
      'DSH Next.exe',
      'b.exe',
    ])
  })

})

describe('formatProcessNamesInput', () => {
  it('用逗号加空格拼回编辑文本，名称内部的空格不变', () => {
    expect(formatProcessNamesInput(['DSH Next.exe', 'feishu.exe'])).toBe('DSH Next.exe, feishu.exe')
    expect(formatProcessNamesInput([])).toBe('')
  })
})
