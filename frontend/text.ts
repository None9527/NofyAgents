const bullet = /^(?:[-*+]\s+|[•·]\s*|\d{1,2}[.、)）](?!\d)\s*)(?=\S)/u
const nextThought = /[，,。！？!?；;\s]\s*(?:还有一件事|另一件事|另外(?![一两三几这那的])|顺便)\s*[，,：:]?\s*|[；;]\s*/u

/** 只拆短输入中明确分开的事项。引文、代码和不完整列表保留原样。 */
export function splitThoughts(text: string): string[] {
  const source = text.trim()
  if (!source) return []
  if (source.length > 480 || /[“「『"\x60（(《{}=]|:\/\//u.test(source)) return [source]

  const lines = source.split(/\r?\n/u).map(line => line.trim()).filter(Boolean)
  if (lines.length > 1 && lines.every(line => bullet.test(line))) {
    return lines.map(line => line.replace(bullet, ''))
  }
  if (lines.some(line => bullet.test(line))) return [source]

  const parts = source.split(nextThought).map(part => part.trim())
  return parts.length <= 8 && parts.every(Boolean) ? parts : [source]
}

const graphemes = new Intl.Segmenter('zh')
const words = new Intl.Segmenter('zh', { granularity: 'word' })

export function shortTitle(text: string, limit = 26): string {
  if (limit <= 0) return ''
  const first = text.trim().split(/\r?\n/u, 1)[0].trim()
  const parts: string[] = []
  for (const { segment } of graphemes.segment(first)) {
    if (parts.length >= limit) return parts.slice(0, -1).join('').trimEnd() + '…'
    parts.push(segment)
  }
  return first
}

const common = new Set(`
我 你 他 她 它 我们 你们 他们 的 了 在 和 但 而 与 都 也 要 用 去 到 从 上 下 过 等 再
想 有 给 让 是 把 做 看 说 就 先 别 帮 对 这 那 个 件 还 后 续 试 记 会 好 很 要是 如果
我想 觉得 怎么 如何 什么 哪个 这个 那个 这些 那些 此处 这里 那里 一个 一件 一下 一起
关于 还是 可以 需要 希望 继续 另外 顺便 还有 之前 后续 现在 今天 明天 昨天 刚才 上次
重新 起来 帮我 看看 想想 看一下 记得 先把 再来 讨论 研究 考虑 思考 处理 记录 整理 记住
问题 事情 想法 内容 东西 方案 版本 任务 暂停 开始 完成
the this that some and for from have with can please will let now about what how help
`.trim().split(/\s+/u))

/** 只返回原文可逐字核对的短语。按分词边界组合，避免跨标点和常见指令误关联。 */
export function relatedPhrase(a: string, b: string): string | null {
  if (!a || !b) return null
  const [shorter, longer] = a.length < b.length ? [a, b] : [b, a]
  const target = longer.length <= 3072 ? longer : longer.slice(0, 2048) + '\n' + longer.slice(-1024)
  let latinWords: Set<string> | undefined
  let best = ''
  let candidates: string[] = []
  for (const { segment, isWordLike } of words.segment(shorter.slice(-512))) {
    if (!isWordLike || common.has(segment.toLowerCase()) || /^\d+$/u.test(segment)) {
      candidates = []
      continue
    }
    candidates = [segment, ...candidates.map(word => word + segment)]
      .filter(word => word.length <= 16)
    for (const phrase of candidates) {
      if (phrase.length < 2 || phrase.length <= best.length) continue
      if (!target.includes(phrase)) continue
      if (/^[a-zA-Z]/u.test(phrase)) {
        if (phrase.length === 2 && phrase !== phrase.toUpperCase()) continue
        latinWords ??= new Set(target.match(/[a-zA-Z0-9_]+/gu))
        if (!latinWords.has(phrase)) continue
      }
      best = phrase
    }
  }
  return best || null
}
