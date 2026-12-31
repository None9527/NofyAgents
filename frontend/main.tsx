import { useEffect, useLayoutEffect, useRef, useState, type SyntheticEvent } from 'react'
import { createRoot } from 'react-dom/client'
import {
  ArrowLeft, ArrowUp, ArrowUpRight, Check, ChevronRight, CircleCheck,
  CornerDownLeft, FilePlus2, GitBranch, History, Link2, Orbit,
  Plus, RotateCcw, SlidersHorizontal, SquarePen, X,
} from 'lucide-react'
import '@fontsource-variable/plus-jakarta-sans'
import './styles.css'
import logo from './nofy.svg'
import { Layers, type Layer } from './Layers.tsx'
import { LiveWorkspace } from './LiveWorkspace.tsx'
import { Presence } from './Presence.tsx'
import {
  NofydClient,
  extractLaunchTicket,
  readConnectionConfig,
  saveConnectionConfig,
  type ConnectionConfig,
} from './nofyd.ts'
import { shortTitle } from './text.ts'
import { findReturn, topicCue } from './return.ts'
import {
  changeItem, capture, emptySpace, readSpace, removeThoughts, revise,
  storageKey, visit, type Place, type Thought,
} from './workspace.ts'

interface Notice {
  text: string
  peek?: string
  merge?: { ids: string[]; raw: string; after: string }
}

const initial = (() => {
  try { return { space: readSpace(), error: '' } }
  catch { return { space: emptySpace, error: '无法读取本机内容，新输入暂时只保留在此页。' } }
})()
const apple = /Mac|iPhone|iPad/.test(navigator.platform)
const firstPlace: Place = { field: 'input', start: 0, end: 0, top: 0, inner: 0 }
const titleOf = (item: Thought, limit = 24) => shortTitle(item.text, limit) || '空白内容'

// 取前后两个实际位置做过渡，输入框和标记在整段交流里各只有一份。
function useContinuity(working: boolean, motion: boolean) {
  const root = useRef<HTMLElement>(null)
  const previous = useRef<{ working: boolean; rects: DOMRect[] }>(undefined)
  useLayoutEffect(() => {
    const nodes = Array.from(root.current!.querySelectorAll<HTMLElement>('.being, .composer'))
    const measure = () => nodes.map(node => node.getBoundingClientRect())
    const last = previous.current
    const rects = measure()
    previous.current = { working, rects }
    if (last && last.working !== working && motion && !matchMedia('(prefers-reduced-motion: reduce)').matches) {
      nodes.forEach((node, i) => {
        const a = last.rects[i]
        const b = rects[i]
        if (!a.width || !b.width) return
        const x = a.left + a.width / 2 - b.left - b.width / 2
        const y = a.top + a.height / 2 - b.top - b.height / 2
        node.animate([
          { transform: 'translate(' + x + 'px, ' + y + 'px) scale(' + a.width / b.width + ')' },
          { transform: 'none' }
        ], { duration: 530, easing: 'cubic-bezier(.22,.77,.19,1)' })
      })
    }
    const onResize = () => { previous.current = { working, rects: measure() } }
    window.addEventListener('resize', onResize)
    return () => window.removeEventListener('resize', onResize)
  }, [working, motion])
  return root
}

function NofyWorkspace({
  connection,
  onApplyConnection,
}: {
  connection: ConnectionConfig
  onApplyConnection: (next: ConnectionConfig) => void
}) {
  const [space, setSpace] = useState(initial.space)
  const [error, setError] = useState(initial.error)
  const [layers, setLayers] = useState<Layer[]>([])
  const [aside, setAside] = useState(false)
  const [quote, setQuote] = useState('')
  const [notice, setNotice] = useState<Notice>()
  const [suggestion, setSuggestion] = useState<ReturnType<typeof findReturn>>()
  const [ignored, setIgnored] = useState<Set<string>>(new Set())
  const main = useRef<HTMLTextAreaElement>(null)
  const field = useRef<HTMLTextAreaElement>(null)
  const attach = useRef<HTMLInputElement>(null)
  const places = useRef({ ...space.places })
  const editing = useRef('')
  const latest = useRef(space)
  const { active, items, trail, drafts } = space
  const current = items.find(item => item.id === active)
  const previous = items.find(item => item.id === trail.at(-1))
  const draftId = (aside ? 'aside:' : '') + active
  const draft = drafts[draftId] ?? ''
  const modal = layers.length > 0
  const tucked = items.filter(item => item.id !== active && !item.done)
  const branches = tucked.filter(item => item.source?.parent === active)
  const cue = topicCue(draft)
  const related = !aside && !cue && tucked.find(item => item.id === suggestion?.id)
  const separate = aside || !!cue || (!!current && /^(?:另外[，,：:\s]|顺便|还有一件事|另一件事)/u.test(draft.trim()))
  const returnTo = trail.at(-1)
  const motion = space.motion
  const canvas = useContinuity(!!current, motion)

  // 输入框和正文共用一个返回点。临时记录和浮层不能改写这个位置。
  const remember = (event: SyntheticEvent<HTMLTextAreaElement>) => {
    if (aside || modal) return
    const el = event.currentTarget
    const paper = el === main.current
    const { selectionStart: start, selectionEnd: end, scrollTop } = el
    const place = places.current[active] || firstPlace
    if (event.type === 'scroll') {
      places.current[active] = { ...place, [paper ? 'top' : 'inner']: scrollTop }
      return
    }
    if (document.activeElement !== el) return
    places.current[active] = {
      field: paper ? 'paper' : 'input', start, end,
      top: paper ? scrollTop : place.top, inner: paper ? place.inner : scrollTop,
    }
    setQuote(paper ? el.value.slice(start, end).trim() : '')
  }

  useLayoutEffect(() => {
    latest.current = space
  }, [space])
  useEffect(() => {
    if (initial.error) return
    const write = () => {
      try {
        localStorage.setItem(storageKey, JSON.stringify({ ...latest.current, places: places.current }))
        setError('')
      } catch {
        setError('浏览器无法保存。请先复制重要内容，再检查可用空间。')
      }
    }
    const saveLater = window.setTimeout(write, 100)
    window.addEventListener('pagehide', write)
    return () => {
      clearTimeout(saveLater)
      window.removeEventListener('pagehide', write)
    }
  }, [space])
  useLayoutEffect(() => {
    const el = field.current!
    el.style.height = '0px'
    el.style.height = el.scrollHeight + 'px'
  }, [draft, active, aside])
  useLayoutEffect(() => {
    if (modal) return
    const place = aside ? { ...firstPlace, start: draft.length, end: draft.length } : places.current[active] || firstPlace
    const el = (place.field === 'paper' && main.current) || field.current!
    if (!matchMedia('(pointer:coarse)').matches || aside || place !== firstPlace) el.focus({ preventScroll: true })
    el.setSelectionRange(place.start, place.end)
    if (main.current) main.current.scrollTop = place.top
    field.current!.scrollTop = place.inner
    if (!aside) {
      places.current[active] = place
      setQuote(el === main.current ? el.value.slice(place.start, place.end).trim() : '')
    }
  }, [active, aside, modal])

  useEffect(() => {
    if (!notice) return
    const id = window.setTimeout(() => setNotice(undefined), notice.merge ? 12000 : 6600)
    return () => clearTimeout(id)
  }, [notice])
  useEffect(() => {
    const timer = window.setTimeout(() => {
      const context = draft.trim() || current?.text || ''
      setSuggestion(aside ? undefined : findReturn(context, tucked, ignored))
    }, 380)
    return () => clearTimeout(timer)
  }, [draft, items, active, ignored, aside])

  const open = (layer: Layer) => setLayers(all => [...all, layer])
  const close = () => setLayers(all => all.slice(0, -1))
  const clearTransient = () => {
    setLayers([])
    setAside(false)
    setQuote('')
    setNotice(undefined)
    setSuggestion(undefined)
    editing.current = ''
  }
  const go = (id: string) => {
    clearTransient()
    setIgnored(new Set())
    setSpace(visit(space, id))
  }
  const toggleAside = () => {
    setNotice(undefined)
    setAside(!aside)
  }
  const changeDraft = (value: string) => setSpace(old =>
    ({ ...old, drafts: { ...old.drafts, [draftId]: value } }))
  const jumpToEnd = () => requestAnimationFrame(() => {
    if (main.current) main.current.scrollTop = main.current.scrollHeight
    field.current?.focus({ preventScroll: true })
  })

  const submit = (quick = false) => {
    if (!draft.trim()) return field.current?.focus()
    const toSide = separate || quick
    const { next, added, combined } = capture(space, { text: draft, aside: toSide, quote, split: !cue })
    next.drafts = { ...drafts, [draftId]: '' }
    editing.current = ''
    if (!aside) places.current[next.active] = { ...firstPlace, top: main.current?.scrollTop || 0 }
    setSpace(next)
    setAside(false)
    setSuggestion(undefined)
    setQuote('')
    if (!toSide) jumpToEnd()
    else if (!aside) field.current?.focus()
    if (added.length) {
      const first = added[0]
      const after = next.items.find(item => item.id === next.active)?.text ?? ''
      setNotice({
        text: cue ? '下次在这里提到「' + cue.topic + '」时提醒' :
          added.length === 1 ? '留在手边 · ' + titleOf(first, 18) : added.length + ' 个想法已留在手边',
        peek: first.id,
        merge: toSide ? undefined : { ids: added.map(item => item.id), raw: combined, after },
      })
    } else setNotice(undefined)
  }
  const undoSplit = () => {
    const merge = notice?.merge
    if (!current || !merge || current.text !== merge.after) return
    const joined = revise(current, merge.raw, '合回原话前')
    setSpace(changeItem(removeThoughts(space, merge.ids), current.id, joined))
    setNotice(undefined)
    jumpToEnd()
  }
  const edit = (value: string) => {
    if (!current) return
    // 同一段连续手写只产生一个历史版本。
    const updated = editing.current === current.id
      ? { text: value, at: Date.now(), done: false }
      : revise(current, value, '手动修改前')
    editing.current = current.id
    setSpace(changeItem(space, active, updated))
    setNotice(undefined)
  }
  const branch = () => {
    if (!quote) return
    const { next, added } = capture(space, { text: quote, aside: true, split: false, quote })
    clearTransient()
    setSpace(visit(next, added[0].id))
  }
  const reviseCurrent = (text: string, reason: string) => {
    if (!current) return
    clearTransient()
    setSpace(changeItem(space, active, revise(current, text, reason)))
    jumpToEnd()
  }
  const loadFile = async (file: File) => {
    if (file.size > 256 * 1024 || !/\.(txt|md|markdown)$/i.test(file.name)) {
      setNotice({ text: '请选择不超过 256 KB 的 TXT 或 Markdown 文件' })
      return
    }
    try {
      const value = await file.text()
      if (!value.trim()) return setNotice({ text: '这份文件是空的' })
      setSpace(old => {
        const original = old.drafts[draftId] || ''
        return { ...old, drafts: { ...old.drafts, [draftId]: original + (original ? '\n' : '') + value } }
      })
      field.current?.focus()
    } catch { setNotice({ text: '无法读取这份文件' }) }
  }
  useEffect(() => {
    const key = (event: KeyboardEvent) => {
      if (event.isComposing) return
      if ((event.ctrlKey || event.metaKey) && event.code === 'KeyK') {
        event.preventDefault()
        if (modal) setLayers([])
        else open({ type: 'all' })
        return
      }
      if (modal) return
      if (event.altKey && event.code === 'KeyJ') {
        event.preventDefault()
        toggleAside()
      }
      if (event.key === 'Escape') {
        if (aside) toggleAside()
        else if (quote) {
          const el = main.current!
          el.setSelectionRange(el.selectionEnd, el.selectionEnd)
          setQuote('')
        } else if (returnTo !== undefined) go(returnTo)
      }
    }
    window.addEventListener('keydown', key)
    return () => window.removeEventListener('keydown', key)
  })

  const toggleDone = (item: Thought) => {
    setSpace(changeItem(space, item.id, { done: !item.done, at: Date.now() }))
    setNotice(undefined)
    if (modal) close()
  }
  const inputLabel = aside ? '随手记' : current ? '补充内容' : '说说你的想法'
  const action = cue ? '记下提醒' : separate ? '留在手边' : current ? '补充到正文' : '展开想法'
  const showAside = () => {
    if (tucked.length === 1) open({ type: 'peek', id: tucked[0].id })
    else open({ type: 'all' })
  }
  return <div className={['workspace', current ? 'working' : 'starting', modal ? 'distant' : '', motion ? '' : 'still'].join(' ')}>
    <header>
      <div className="brand"><img alt="" src={logo} />Nofy</div>
      <nav aria-label="工作空间">
        {current && <button className="icon" onClick={() => go('')} aria-label="新的想法" title="新的想法"><SquarePen /></button>}
        <button className="overview" title="查看全局" onClick={() => open({ type: 'all' })}>
          <Orbit size={18} /><span>全局</span><kbd>{apple ? '⌘ K' : 'Ctrl K'}</kbd>
        </button>
        <i className="divider"></i>
        <button className="conn-pill offline" onClick={() => open({ type: 'settings' })} title="当前为离线原型，点击可连接 nofyd">
          <i /><span>离线</span>
        </button>
        <button className="icon" onClick={() => open({ type: 'settings' })} aria-label="偏好与快捷键" title="偏好与快捷键">
          <SlidersHorizontal />
        </button>
      </nav>
    </header>
    {error && <div className="error" role="alert">{error}</div>}
    <main ref={canvas}>
      {returnTo !== undefined && previous &&
        <button className="back" onClick={() => go(returnTo)}>
          <ArrowLeft size={16} />{titleOf(previous, 15)}
        </button>}
      <div className="paper">
        <div className="paper-head">
          <button className="being" aria-label={current ? '查看来路' : '聚焦输入'} onClick={() => {
            if (current) open({ type: 'history' })
            else field.current?.focus()
          }} tabIndex={current ? 0 : -1}>
            <Presence motion={motion} compact={!!current} activity={draft.length} />
          </button>
          {current && <>
            <span className="paper-name">{current.done ? '已完成' : '当前想法'}</span>
            <div className="tools">
              <button onClick={() => open({ type: 'history' })}><History/>来路</button>
              <button onClick={() => toggleDone(current)}>{current.done ? <><RotateCcw/>重开</> : <><CircleCheck/>完成</>}</button>
            </div>
          </>}
        </div>
        {current && <div className="body-wrap" key={current.id}>
          <textarea className="body-text" ref={main} aria-label="正文" placeholder="直接在这里写…" value={current.text}
            onChange={event => { remember(event); edit(event.target.value) }}
            onSelect={remember} onScroll={remember} onFocus={remember} onBlur={() => { editing.current = '' }} />
          {branches.length > 0 && <div className="connections" aria-label="从这里展开的想法">
            {branches.slice(0, 3).map(item => <button key={item.id} onClick={() => open({ type: 'peek', id: item.id })}>
              <span>{titleOf(item, 34)}</span><ChevronRight size={14} />
            </button>)}
            {branches.length > 3 && <button onClick={() => open({ type: 'history' })}>还有 {branches.length - 3} 条</button>}
          </div>}
        </div>}
      </div>
      <section className="dock">
        <div className="shelf" aria-live="polite">
          {aside ? <div className="capture-label">
            <GitBranch size={16}/><span>{quote ? '关于「' + shortTitle(quote, 17) + '」' : '随手记'}</span>
            <button onClick={toggleAside} aria-label="收起随手记">收起 <X size={14}/></button>
          </div> : quote ? <div className="pick">
            <span>「{shortTitle(quote, 16)}」</span>
            <button onClick={toggleAside}><GitBranch />记在这里</button>
            <button onClick={branch}><ArrowUpRight />单独展开</button>
          </div> : notice && !(related && draft.trim()) ? <div className="notice">
            {notice.peek ? <button className="lead" onClick={() => open({ type: 'peek', id: notice.peek! })}>
              <Check size={16} /><span>{notice.text}</span><ChevronRight size={14}/>
            </button> : <span>{notice.text}</span>}
            {notice.merge && <button onClick={undoSplit}>合回原话</button>}
            <button className="icon" onClick={() => setNotice(undefined)} aria-label="收起提示"><X /></button>
          </div> : related && suggestion ? <div className="notice">
            <button className="lead" onClick={() => open({ type: 'peek', id: related.id })}>
              <Link2 size={16}/><span>{suggestion.reminder ? '你让我提醒你 · ' + suggestion.reminder :
                '也提到「' + suggestion.phrase + '」 · ' + titleOf(related, 16)}</span><ChevronRight size={14}/>
            </button>
            <button className="icon" aria-label="忽略这次关联" onClick={() => setIgnored(old => new Set(old).add(related.id))}><X /></button>
          </div> : tucked.length > 0 ? <button className="tucked" onClick={showAside}>
            <GitBranch size={15}/>手边 · {tucked.length}<ChevronRight size={14}/>
          </button> : null}
        </div>
        <div className={'composer' + (aside ? ' aside' : '')} onClick={event => {
          if (event.target === event.currentTarget) field.current?.focus()
        }} onDragOver={event => event.preventDefault()} onDrop={event => {
          if (!event.dataTransfer.files.length) return
          event.preventDefault()
          void loadFile(event.dataTransfer.files[0])
        }}>
          <textarea ref={field} aria-label={inputLabel} rows={1} value={draft}
            placeholder={aside ? '先放在手边，稍后再看…' : current ? '接着说，或随手记下另一件事…' : '在想什么？'}
            onFocus={remember} onSelect={remember} onScroll={remember}
            onChange={event => { remember(event); changeDraft(event.target.value) }}
            onKeyDown={event => {
              if (event.key !== 'Enter' || event.nativeEvent.isComposing || event.keyCode === 229 || event.shiftKey) return
              event.preventDefault()
              submit(event.altKey)
            }} />
          <div className="bar">
            <input hidden ref={attach} type="file" accept=".txt,.md,.markdown" onChange={event => {
              const file = event.target.files?.[0]
              if (file) void loadFile(file)
              event.target.value = ''
            }}/>
            <button className="icon add" title="带入文本文件 (.txt, .md)" aria-label="带入文本文件" onClick={() => attach.current?.click()}>
              {aside ? <FilePlus2 /> : <Plus />}
            </button>
            <i className="divider"></i>
            <button className="jot" onClick={toggleAside} aria-pressed={aside} title="随手记 · Alt J">
              {aside ? <><ArrowLeft size={17}/>回到刚才</> : <><GitBranch size={17}/>随手记{drafts['aside:' + active]?.trim() && <i/>}</>}
            </button>
            <div className="spacer"/>
            {draft.trim() && <span className="action-text">{action}<CornerDownLeft size={13}/></span>}
            <button className="send" title={action} aria-label={action} disabled={!draft.trim()} onClick={() => submit()}>
              {aside ? <Check /> : <ArrowUp strokeWidth={2.25} />}
            </button>
          </div>
        </div>
      </section>
    </main>
    {layers.map((layer, index) => <Layers key={layer.type} space={space} connection={connection} onApplyConnection={onApplyConnection} stack={layers.slice(0, index + 1)} open={open} close={close} go={go}
      toggle={toggleDone} preference={key => setSpace({ ...space, [key]: !space[key] })}
      combine={item => reviseCurrent([current?.text, item.text].filter(Boolean).join('\n\n'), '合入前')}
      remove={item => {
        const next = removeThoughts(space, [item.id])
        delete places.current[item.id]
        setSpace(next)
        clearTransient()
      }} restore={value => reviseCurrent(value, '恢复前')} />)}
  </div>
}

function App() {
  const [connection, setConnection] = useState<ConnectionConfig>(() => readConnectionConfig())
  const [csrfToken, setCsrfToken] = useState('')
  const [motion, setMotion] = useState(() => initial.space.motion)

  useEffect(() => {
    const ticket = extractLaunchTicket(window.location.hash)
    if (!ticket) return
    window.history.replaceState(null, '', window.location.pathname + window.location.search)
    const client = new NofydClient({ authMode: 'dev-proxy' })
    client
      .bootstrapDevProxy(ticket)
      .then(result => {
        setCsrfToken(result.csrfToken)
        const next: ConnectionConfig = {
          ...readConnectionConfig(),
          mode: 'live',
          authMode: 'dev-proxy',
        }
        saveConnectionConfig(next)
        setConnection(next)
      })
      .catch(() => {
        const next: ConnectionConfig = {
          ...readConnectionConfig(),
          mode: 'live',
          authMode: 'dev-proxy',
        }
        saveConnectionConfig(next)
        setConnection(next)
      })
  }, [])

  const applyConnection = (next: ConnectionConfig) => {
    saveConnectionConfig(next)
    setConnection(next)
  }

  if (connection.mode === 'live') {
    return (
      <LiveWorkspace
        config={connection}
        initialCsrfToken={csrfToken || undefined}
        motion={motion}
        onApplyConnection={applyConnection}
        onToggleMotion={() => setMotion(old => !old)}
      />
    )
  }

  return <NofyWorkspace connection={connection} onApplyConnection={applyConnection} />
}

createRoot(document.getElementById('root')!).render(<App />)
