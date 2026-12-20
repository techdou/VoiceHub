/**
 * 应用规则里进程名 / Bundle ID 输入的解析与回填。
 *
 * 分隔符只认中英文逗号和换行：进程名本身可能带空格（例如 `DSH Next.exe`），
 * 所以不能像旧实现那样把空白字符也当分隔符。
 */
export function parseProcessNamesInput(raw: string): string[] {
  const names = raw
    .split(/[,\uFF0C\r\n]+/)
    .map((item) => item.trim())
    .filter(Boolean)
  // 按首次出现顺序去重，与热词输入等现有列表输入的语义保持一致。
  return Array.from(new Set(names))
}

/** 编辑框回填：用 `, ` 拼回文本，但不会改动名称内部的空格。 */
export function formatProcessNamesInput(names: string[]): string {
  return names.join(', ')
}
