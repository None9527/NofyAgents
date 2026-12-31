import { relatedPhrase } from './text.ts'
import type { Thought } from './workspace.ts'

export function topicCue(text: string) {
  const match = /^(?:等我|下次我?|以后我?|再)(?:再)?(?:聊到|说到|提到|谈到)\s*[「“]?([^，,。；;！!？?\n」”]{1,28}?)[」”]?(?:的时候|时)?[，,\s]*提醒我[，,：:\s]*(.+)$/u.exec(text.trim())
  if (!match || !match[1].trim() || !match[2].trim()) return null
  return { topic: match[1].trim(), content: match[2].trim() }
}

export function findReturn(context: string, candidates: Thought[], ignored: Set<string>) {
  if (!context || topicCue(context)) return
  let best: { phrase: string; id: string; reminder?: string } | undefined
  for (const item of candidates) {
    if (item.done || ignored.has(item.id) || item.text === context) continue
    const cue = topicCue(item.text)
    if (cue) {
      if (context.includes(cue.topic)) return { phrase: cue.topic, id: item.id, reminder: cue.content }
      continue
    }
    const phrase = relatedPhrase(context, item.text)
    if (phrase && phrase.length > (best?.phrase.length || 0)) best = { phrase, id: item.id }
  }
  return best
}
