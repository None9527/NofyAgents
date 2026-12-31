import { splitThoughts } from './text.ts'

export interface Revision {
  at: number
  text: string
  reason: string
}

export interface Thought {
  id: string
  text: string
  at: number
  revisions: Revision[]
  source?: { parent: string; quote: string }
  done: boolean
}

export interface Place {
  field: 'paper' | 'input'
  start: number
  end: number
  top: number
  inner: number
}

export interface Space {
  active: string
  items: Thought[]
  trail: string[]
  drafts: Record<string, string>
  places: Record<string, Place>
  automatic: boolean
  motion: boolean
}

export type Capture = {
  text: string
  aside?: boolean
  split?: boolean
  quote?: string
}

export const emptySpace: Space = {
  active: '', items: [], trail: [], drafts: {}, places: {}, automatic: true, motion: true,
}

export const storageKey = 'nofy.frontend.v1'

export function readSpace(): Space {
  const stored = window.localStorage.getItem(storageKey)
  if (!stored) return emptySpace
  const parsed: Space = JSON.parse(stored)
  if (!Array.isArray(parsed.items) || !parsed.drafts || !parsed.places || !Array.isArray(parsed.trail))
    throw new Error('无法读取本机内容')
  return parsed
}

export function changeItem(space: Space, id: string, change: Partial<Thought>): Space {
  return { ...space, items: space.items.map(item => item.id === id ? { ...item, ...change } : item) }
}

export function visit(space: Space, id: string): Space {
  if (id === space.active) return space
  const past = space.trail.lastIndexOf(id)
  const trail = past >= 0 ? space.trail.slice(0, past) : [...space.trail, space.active].slice(-32)
  return { ...space, active: id, trail }
}

export function revise(item: Thought, text: string, reason: string, at = Date.now()): Thought {
  if (item.text === text) return item
  const previous = { text: item.text, at: item.at, reason }
  return { ...item, at, text, done: false, revisions: [previous, ...item.revisions].slice(0, 32) }
}

// 一次输入只改变一份当前稿，其余内容保留来路。拆分前的原文单独存下。
export function capture(space: Space, { text, aside, split, quote }: Capture) {
  const raw = text.trim()
  const parts = split === false || !space.automatic ? [raw] : splitThoughts(raw)
  const current = space.items.find(item => item.id === space.active)
  if (!raw) return { next: space, added: [], combined: '' }
  const at = Date.now()
  const active = aside ? space.active : space.active || crypto.randomUUID()
  const create = (value: string, id: string, source?: Thought['source']): Thought => ({
    id, text: value, at, revisions: [], source, done: false,
  })
  const items = [...space.items]
  let combined = ''
  if (!aside) {
    const first = parts.shift()!
    const prefix = current?.text.trim() ? current.text + '\n\n' : ''
    combined = prefix + raw
    const updated = current ? revise(current, prefix + first, '补充前', at) : create(first, active)
    if (parts.length) updated.revisions.unshift({ at, text: combined, reason: '拆分前的原文' })
    if (!current) items.unshift(updated)
    else items[items.indexOf(current)] = updated
  }
  const added = parts.map(value => create(value, crypto.randomUUID(), active ?
    { parent: active, quote: quote || (aside ? current?.text.slice(0, 140) || '' : raw) } : undefined))
  const next: Space = { ...space, active, items: [...added, ...items] }
  return { next, added, combined }
}

export function removeThoughts(space: Space, ids: string[]): Space {
  const items = space.items.filter(item => !ids.includes(item.id))
  const trail = space.trail.filter(id => !ids.includes(id))
  const active = ids.includes(space.active) ? trail.pop() || '' : space.active
  const drafts = { ...space.drafts }
  const places = { ...space.places }
  for (const id of ids) {
    delete drafts[id]
    delete drafts['aside:' + id]
    delete places[id]
  }
  return { ...space, items, trail, active, drafts, places }
}
