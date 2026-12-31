import { useEffect, useRef, useState, type ReactNode } from 'react'
import {
  ArrowLeft, ArrowUpRight, Check, CheckCircle2, ChevronRight, Circle, CornerDownLeft,
  Feather, GitBranch, History, ListTree, Orbit, RotateCcw, Search, Trash2, X,
} from 'lucide-react'
import { shortTitle } from './text.ts'
import type { Space, Thought } from './workspace.ts'
import { ConnectionSettings } from './ConnectionSettings.tsx'
import type { ConnectionConfig } from './nofyd.ts'

export type Layer =
  | { type: 'all' | 'history' | 'settings' }
  | { type: 'peek' | 'delete'; id: string }

interface Actions {
  space: Space
  connection: ConnectionConfig
  onApplyConnection: (next: ConnectionConfig) => void
  open: (layer: Layer) => void
  close: () => void
  go: (id: string) => void
  toggle: (item: Thought) => void
  remove: (item: Thought) => void
  restore: (text: string) => void
  preference: (key: 'motion' | 'automatic') => void
  combine: (item: Thought) => void
}

function when(time: number) {
  const date = new Date(time)
  return new Intl.DateTimeFormat('zh-CN', {
    month: 'numeric', day: 'numeric', hour: '2-digit', minute: '2-digit',
  }).format(date)
}

export function ThoughtLayer({ children, label, dismiss, back }: {
  children: ReactNode; label: string; dismiss: () => void; back?: () => void
}) {
  const dialog = useRef<HTMLDialogElement>(null)
  useEffect(() => {
    const el = dialog.current!
    el.showModal()
    el.querySelector<HTMLElement>('[data-focus]')?.focus()
    return () => el.close()
  }, [])
  return <dialog ref={dialog} aria-label={label} onCancel={event => {
    event.preventDefault()
    dismiss()
  }} onClick={event => {
    if (event.target === event.currentTarget) dismiss()
  }}>
    <section className="layer">
      <div className="layer-heading">
        {back && <button className="icon" onClick={back} aria-label="返回"><ArrowLeft /></button>}
        <h2>{label}</h2>
        <button className="icon" onClick={dismiss} aria-label="关闭"><X /></button>
      </div>
      {children}
    </section>
  </dialog>
}

function Overview({ space, open, go }: Actions) {
  const [query, setQuery] = useState('')
  const [index, setIndex] = useState(0)
  const filter = query.trim().toLocaleLowerCase()
  const recent = [...space.items]
    .filter(item => (item.text + '\n' + (item.source?.quote ?? '')).toLocaleLowerCase().includes(filter))
    .sort((a, b) => b.at - a.at)
  const groups: [string, Thought[]][] = [
    ['眼前', recent.filter(item => item.id === space.active)],
    ['手边', recent.filter(item => item.id !== space.active && !item.done)],
    ['已完成', recent.filter(item => item.id !== space.active && item.done)],
  ]
  const results = groups.flatMap(group => group[1])
  const list = useRef<HTMLDivElement>(null)
  useEffect(() => {
    list.current?.querySelector('.picked')?.scrollIntoView({ block: 'nearest' })
  }, [index, query])
  return <>
    <div className="search">
      <Search size={17} />
      <input placeholder="找一段话，或一个想法" data-focus="" aria-label="搜索全部内容" value={query}
        onChange={event => { setQuery(event.target.value); setIndex(0) }}
        onKeyDown={event => {
          if (event.nativeEvent.isComposing || !results.length) return
          if (event.key === 'Enter') go(results[index].id)
          if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
            event.preventDefault()
            setIndex((index + (event.key === 'ArrowDown' ? 1 : -1) + results.length) % results.length)
          }
        }} />
      {query && <button className="icon" aria-label="清除搜索" onClick={() => { setQuery(''); setIndex(0) }}><X /></button>}
    </div>
    <div className="scroll-list" ref={list}>
      {groups.map(([name, entries]) => entries.length > 0 && <div key={name}>
        <h3>{name} <span>{entries.length}</span></h3>
        {entries.map(item => {
          const parent = item.source && space.items.find(other => other.id === item.source?.parent)
          const children = space.items.filter(other => other.source?.parent === item.id)
          const picked = results[index] === item
          return <div key={item.id} className={'result' + (picked ? ' picked' : '')}>
            <button className="result-text" onClick={() => go(item.id)}>
              {item.done ? <CheckCircle2 /> : item.id === space.active ? <Orbit /> : <Circle />}
              <span>
                <strong>{shortTitle(item.text, 42) || '空白内容'}</strong>
                <small>
                  {parent ? <><GitBranch size={12} /> {shortTitle(parent.text, 16)}</> : when(item.at)}
                  {children.length > 0 && ' · 关联 ' + children.length + ' 条'}
                </small>
              </span>
              {picked && <CornerDownLeft size={14} />}
            </button>
            <button className="glance" onClick={() => open({ type: 'peek', id: item.id })}>看一眼</button>
          </div>
        })}
      </div>)}
      {!results.length && <p className="empty">{query ? '没有找到这段内容' : '还没有留下的想法'}</p>}
    </div>
  </>
}

function Lineage({ space, restore, open }: Actions) {
  const item = space.items.find(other => other.id === space.active)!
  const [index, setIndex] = useState(-1)
  const revision = item.revisions[index]
  const connections = space.items.filter(other => other.id === item.source?.parent || other.source?.parent === item.id)
  return <div className="scroll-list history">
    {item.source && <><h3>当时的原话</h3><blockquote>{item.source.quote}</blockquote></>}
    {connections.length > 0 && <>
      <h3>一起提到的内容</h3>
      {connections.map(other => <button key={other.id} className="line-button" onClick={() => open({ type: 'peek', id: other.id })}>
        <GitBranch size={16}/><span>{shortTitle(other.text)}</span><ChevronRight size={15}/>
      </button>)}
    </>}
    <h3>版本</h3>
    {[{ text: item.text, at: item.at, reason: '当前' }, ...item.revisions].map((entry, position) =>
      <div key={position}>
        <button className="line-button" aria-expanded={position - 1 === index}
          onClick={() => setIndex(position - 1)}>
          <History size={16} /><span>{entry.reason} · {when(entry.at)}</span><ChevronRight size={15}/>
        </button>
        {position - 1 === index && <div className="revision">
          <p>{entry.text || '空白内容'}</p>
          {revision && item.text !== revision.text && <button className="soft" onClick={() => restore(revision.text)}>
            <RotateCcw size={14}/> 恢复这一版
          </button>}
        </div>}
      </div>
    )}
  </div>
}

export function Layers(props: Actions & { stack: Layer[] }) {
  const { space, open, go, close, stack } = props
  const layer = stack.at(-1)!
  const titles = { all: '全局', peek: '看一眼', history: '来路', settings: '偏好与快捷键', delete: '移除这条内容？' }
  const item = 'id' in layer ? space.items.find(other => other.id === layer.id) : null
  const canCombine = !!item && !!space.active && space.active !== item.id && !!item.text.trim()
  return <ThoughtLayer label={titles[layer.type]} dismiss={close} back={stack.length > 1 ? close : undefined} key={layer.type}>
    {layer.type === 'all' && <Overview {...props} />}
    {layer.type === 'history' && <Lineage {...props} />}
    {layer.type === 'peek' && item && <>
      <div className="scroll-list preview">
        <small>{item.done ? '已完成 · ' : ''}{when(item.at)}</small>
        <p>{item.text || '空白内容'}</p>
        {item.source?.quote && <><h3>当时的原话</h3><blockquote>{item.source.quote}</blockquote></>}
      </div>
      <div className="actions">
        <button className="icon danger" aria-label="移除" onClick={() => open({ type: 'delete', id: item.id })}><Trash2 /></button>
        <button className="soft" onClick={() => props.toggle(item)}>{item.done ? <RotateCcw /> : <Check />}{item.done ? '重新打开' : '完成'}</button>
        {canCombine && <button className="soft" onClick={() => props.combine(item)} title="复制内容到当前正文，保留原文"><ListTree />接到正文</button>}
        <button className="primary" onClick={() => go(item.id)}>展开<ArrowUpRight /></button>
      </div>
    </>}
    {layer.type === 'delete' && item && <>
      <div className="scroll-list preview">
        <p>{shortTitle(item.text, 60) || '空白内容'}</p>
        <small>会移除这条内容、它的版本和草稿。其他内容中引用的片段会保留。</small>
      </div>
      <div className="actions">
        <button className="soft" onClick={close}>取消</button>
        <button className="primary red" onClick={() => props.remove(item)}>移除</button>
      </div>
    </>}
    {layer.type === 'settings' && <div className="scroll-list preferences">
      <ConnectionSettings config={props.connection} onApply={props.onApplyConnection} />
      {([['automatic', '拆开一句话里的多件事', '识别「另外」「顺便」和分号等明确分隔。'],
         ['motion', '动态效果', '跟随输入轻微变化，遵循系统的减少动态效果设置。']] as const)
        .map(([key, title, description]) => <button className="setting" role="switch" key={key}
          aria-checked={space[key]} onClick={() => props.preference(key)}>
          <span>{title}<small>{description}</small></span><i />
        </button>)}
      <h3>快捷键</h3>
      {[[<Feather />, '随手记', 'Alt J'], [<Orbit />, '全局', 'Ctrl / ⌘ K'], [<CornerDownLeft />, '输入框内换行', 'Shift Enter'], [<ArrowLeft />, '收起或返回', 'Esc']].map(([icon, label, key]) =>
        <div className="shortcut" key={String(label)}>{icon}<span>{label}</span><kbd>{key}</kbd></div>)}
    </div>}
  </ThoughtLayer>
}
