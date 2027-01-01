import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react'
import {
  AlertCircle,
  ArrowDown,
  ArrowLeft,
  ArrowUp,
  ChevronDown,
  ChevronRight,
  CircleCheck,
  CornerDownLeft,
  Cpu,
  GitBranch,
  History,
  Orbit,
  Plus,
  RotateCcw,
  SlidersHorizontal,
  Square,
  SquarePen,
  Terminal,
  Wrench,
  X,
} from 'lucide-react'
import logo from './nofy.svg'
import { LiveLayers, type LiveLayer } from './LiveLayers.tsx'
import { Presence } from './Presence.tsx'
import {
  NofydClient,
  NofydError,
  createEmptyRunProjection,
  mergeWorkPages,
  newOperationKey,
  reduceRunEvent,
  type ApprovalScope,
  type ConnectionConfig,
  type HumanGateItem,
  type LiveRunProjection,
  type ModelRetryItem,
  type PendingApprovalItem,
  type RunInputRequest,
  type SessionSendInput,
  type RunRecoveryView,
  type SessionState,
  type SessionTurn,
  type WorkNode,
} from './nofyd.ts'
import { shortTitle } from './text.ts'

interface LocalUtterance {
  id: string
  runId?: string
  kind: 'turn' | 'steer' | 'follow_up'
  text: string
  at: number
  status?: 'sending' | 'pending' | 'claimed' | 'delivered' | 'rejected' | 'unconfirmed'
}

type PendingSubmit =
  | { kind: 'input'; runId: string; sessionId: string; payload: RunInputRequest }
  | { kind: 'turn'; payload: SessionSendInput }

interface LiveWorkspaceProps {
  config: ConnectionConfig
  initialCsrfToken?: string
  motion: boolean
  onApplyConnection: (next: ConnectionConfig) => void
  onToggleMotion: () => void
}

const apple = typeof navigator !== 'undefined' && /Mac|iPhone|iPad/.test(navigator.platform)

function sessionTitle(session: SessionState | undefined, limit = 26): string {
  if (!session) return ''
  const name = session.display_name?.trim() || `${session.program || session.system} · ${session.session_id.slice(-8)}`
  return shortTitle(name, limit)
}

function statusBadge(
  session: SessionState | undefined,
  projection: LiveRunProjection | null,
  decisionCount: number,
  cancelRequested: boolean,
): { label: string; tone: 'calm' | 'active' | 'warn' } {
  if (decisionCount > 0) return { label: `等你决定 · ${decisionCount}`, tone: 'warn' }
  if (cancelRequested && (session?.busy || projection?.phase === 'running')) {
    return { label: '已请求停止…', tone: 'warn' }
  }
  if (projection?.phase === 'running' || session?.busy) {
    const runningTool = projection?.tools.find(t => t.status === 'running')
    if (runningTool) return { label: `执行中 · ${shortTitle(runningTool.name, 16)}`, tone: 'active' }
    return { label: '推进中', tone: 'active' }
  }
  if (projection?.phase === 'paused') return { label: '已暂停', tone: 'warn' }
  if (projection?.phase === 'cancelled') return { label: '已停止', tone: 'calm' }
  if (projection?.phase === 'failed' || projection?.phase === 'budget_exceeded') {
    return { label: '需要查看', tone: 'warn' }
  }
  if (session?.lifecycle === 'closed' || session?.archived) return { label: '已完成', tone: 'calm' }
  return { label: '就绪', tone: 'calm' }
}

function formatSnippet(value: unknown, limit = 240): string {
  if (value === null || value === undefined) return ''
  const raw = typeof value === 'string' ? value : JSON.stringify(value)
  return raw.length > limit ? raw.slice(0, limit) + '…' : raw
}

export function LiveWorkspace({
  config,
  initialCsrfToken,
  motion,
  onApplyConnection,
  onToggleMotion,
}: LiveWorkspaceProps) {
  const client = useMemo(
    () =>
      new NofydClient({
        authMode: config.authMode,
        endpoint: config.endpoint,
        token: config.token,
        csrfToken: initialCsrfToken,
      }),
    [config.authMode, config.endpoint, config.token, initialCsrfToken],
  )

  const [connStatus, setConnStatus] = useState<'connecting' | 'connected' | 'reconnecting' | 'error'>('connecting')
  const [connError, setConnError] = useState('')
  const [sessions, setSessions] = useState<SessionState[]>([])
  const [activeSessionId, setActiveSessionId] = useState('')
  const [trail, setTrail] = useState<string[]>([])
  const [layers, setLayers] = useState<LiveLayer[]>([])

  const [drafts, setDrafts] = useState<Record<string, string>>({})
  const [inflightMode, setInflightMode] = useState<'steer' | 'follow_up'>('steer')
  const [sending, setSending] = useState(false)
  const [cancelRequestedRunId, setCancelRequestedRunId] = useState('')

  const [turns, setTurns] = useState<SessionTurn[]>([])
  const [activeRunId, setActiveRunId] = useState('')
  const [projection, setProjection] = useState<LiveRunProjection | null>(null)
  const [activeRecovery, setActiveRecovery] = useState<RunRecoveryView | null>(null)
  const [pendingDecisionSessions, setPendingDecisionSessions] = useState<Set<string>>(new Set())
  const [workNodes, setWorkNodes] = useState<WorkNode[]>([])
  const [showWorkDrawer, setShowWorkDrawer] = useState(false)
  const [expandedToolId, setExpandedToolId] = useState('')
  const [utterancesBySession, setUtterancesBySession] = useState<Record<string, LocalUtterance[]>>({})

  const [notice, setNotice] = useState<{ text: string; action?: 'all' | 'decisions' | 'settings' } | null>(null)
  const [hasUnreadBelow, setHasUnreadBelow] = useState(false)
  const [includeArchivedCache, setIncludeArchivedCache] = useState(false)

  const streamRef = useRef<HTMLDivElement>(null)
  const fieldRef = useRef<HTMLTextAreaElement>(null)
  const attachRef = useRef<HTMLInputElement>(null)
  const nearBottomRef = useRef(true)
  const scrollMapRef = useRef<Record<string, number>>({})
  const selectionRef = useRef<{ start: number; end: number }>({ start: 0, end: 0 })
  const prevModalRef = useRef(false)
  const sessionsRef = useRef<SessionState[]>(sessions)
  const activeSessionIdRef = useRef(activeSessionId)
  const activeRunIdRef = useRef(activeRunId)
  const includeArchivedRef = useRef(includeArchivedCache)
  const pendingSubmitsRef = useRef<Record<string, PendingSubmit>>({})

  sessionsRef.current = sessions
  activeSessionIdRef.current = activeSessionId
  activeRunIdRef.current = activeRunId
  includeArchivedRef.current = includeArchivedCache

  const activeSession = sessions.find(s => s.session_id === activeSessionId)
  const previousSession = sessions.find(s => s.session_id === trail.at(-1))
  const draftKey = activeSessionId || '__new__'
  const draft = drafts[draftKey] ?? ''
  const modal = layers.length > 0

  const isRunning = Boolean(
    activeSession?.busy || projection?.phase === 'running',
  )
  const activeDecisionCount =
    (activeRecovery?.approvals.length ?? 0) +
    (activeRecovery?.human_gates.length ?? 0) +
    (activeRecovery?.model_retry ? 1 : 0)
  const otherDecisionCount = Array.from(pendingDecisionSessions).filter(id => id !== activeSessionId).length
  const attachedWork = workNodes.filter(
    node => node.work_id !== activeRunId && (node.parent_work_id !== null || node.kind !== 'agent'),
  )
  const activeAttachedCount = attachedWork.filter(
    node => node.status === 'running' || node.status === 'queued' || node.status === 'waiting' || node.status === 'paused',
  ).length

  const badge = statusBadge(
    activeSession,
    projection,
    activeDecisionCount,
    Boolean(cancelRequestedRunId && cancelRequestedRunId === activeRunId),
  )

  const openLayer = (layer: LiveLayer) => setLayers(all => [...all, layer])
  const closeLayer = () => setLayers(all => all.slice(0, -1))

  const refreshSessions = useCallback(
    async (includeArchived?: boolean) => {
      const archivedFlag = includeArchived ?? includeArchivedRef.current
      if (includeArchived !== undefined) {
        includeArchivedRef.current = includeArchived
        setIncludeArchivedCache(includeArchived)
      }
      const list = await client.listSessions({ limit: 100, includeArchived: archivedFlag })
      setSessions(list.sessions)

      // Check recovery on busy sessions (bounded) to surface pending decisions in 余光 / 全局.
      const candidates = list.sessions
        .filter(s => s.busy || s.active_run_id)
        .slice(0, 6)
      const pendingSet = new Set<string>()
      const knownSet = new Set<string>()
      await Promise.all(
        candidates.map(async s => {
          const runId = s.active_run_id || s.root_run_id
          if (!runId) return
          try {
            const rec = await client.inspectRunRecovery(runId)
            if (rec.complete !== false) knownSet.add(s.session_id)
            if (rec.approvals.length > 0 || rec.human_gates.length > 0 || rec.model_retry) {
              pendingSet.add(s.session_id)
            }
          } catch {
            // Non-fatal while probing background sessions.
          }
        }),
      )
      setPendingDecisionSessions(old => {
        const confirmed = new Set(pendingSet)
        // The background query is deliberately bounded; retain last-known
        // attention for candidates whose recovery could not be observed.
        for (const id of old) if (list.sessions.some(s => s.session_id === id && (s.busy || s.active_run_id)) && !knownSet.has(id)) confirmed.add(id)
        return confirmed
      })
    },
    [client],
  )

  const refreshActiveDetails = useCallback(
    async (sessionId: string, knownRunId?: string) => {
      if (!sessionId) return
      try {
        const [turnsRes, sessionWorkPage] = await Promise.all([
          client.inspectSessionTurns(sessionId, { limit: 100 }),
          client.listSessionWork(sessionId, { limit: 64 }).catch(() => null),
        ])
        if (activeSessionIdRef.current !== sessionId) return
        setTurns(turnsRes.turns)

        const currentSession = sessionsRef.current.find(s => s.session_id === sessionId)
        const latestRun =
          knownRunId ||
          currentSession?.active_run_id ||
          turnsRes.turns.at(-1)?.run_id ||
          currentSession?.root_run_id ||
          ''

        if (latestRun) {
          setActiveRunId(prev => (prev === latestRun ? prev : latestRun))
          setActiveRecovery(old => old?.run_id === latestRun ? old : null)
          const [rec, runWorkPage] = await Promise.all([
            client.inspectRunRecovery(latestRun).catch(() => undefined),
            client.listRunWork(latestRun, { limit: 64 }).catch(() => null),
          ])
          if (activeSessionIdRef.current !== sessionId) return
          setWorkNodes(mergeWorkPages(runWorkPage, sessionWorkPage))
          if (rec === undefined) {
            setActiveRecovery(old => old?.run_id === latestRun ? { ...old, complete: false } : null)
            setNotice({ text: '当前恢复状态暂时无法确认，保留上次已知待处理事项。' })
            return
          }
          setActiveRecovery(rec)
          setPendingDecisionSessions(old => {
            const next = new Set(old)
            if (rec && (rec.approvals.length > 0 || rec.human_gates.length > 0 || rec.model_retry)) {
              next.add(sessionId)
            } else if (rec?.complete !== false) {
              next.delete(sessionId)
            }
            return next
          })
        } else {
          setWorkNodes(mergeWorkPages(null, sessionWorkPage))
        }
      } catch {
        // Handled calmly by connection/workspace error state.
      }
    },
    [client],
  )

  // Initial connection probe + workspace invalidation SSE stream.
  useEffect(() => {
    let cancelled = false
    let wsStream: { close: () => void } | null = null

    const boot = async () => {
      setConnStatus('connecting')
      setConnError('')
      try {
        if (config.authMode === 'dev-proxy' && !client.getCsrfToken()) {
          await client.resumeDevProxySession()
        }
        await client.probe()
        if (cancelled) return
        setConnStatus('connected')
        await refreshSessions(false)
        if (cancelled) return
        wsStream = client.streamWorkspaceChanges({
          onStatus: status => {
            if (cancelled) return
            if (status === 'open') {
              setConnStatus('connected')
              setConnError('')
              void refreshSessions().catch(() => {})
              if (activeSessionIdRef.current) void refreshActiveDetails(activeSessionIdRef.current, activeRunIdRef.current || undefined)
            } else if (status === 'reconnecting') setConnStatus('reconnecting')
            else if (status === 'closed') setConnStatus('error')
          },
          onChange: change => {
            if (cancelled) return
            if (change.sessions || change.runs) {
              void refreshSessions().catch(() => {})
            }
            if (change.runs && activeSessionIdRef.current) {
              void refreshActiveDetails(
                activeSessionIdRef.current,
                activeRunIdRef.current || undefined,
              )
            }
          },
          onError: err => {
            if (cancelled) return
            setConnError(err.message)
            if (err.status === 401 || err.status === 403) setConnStatus('error')
          },
        })
      } catch (err) {
        if (cancelled) return
        setConnStatus('error')
        setConnError(err instanceof Error ? err.message : '无法连接到 nofyd')
      }
    }

    void boot()
    return () => {
      cancelled = true
      wsStream?.close()
    }
  }, [client, config.authMode, refreshSessions, refreshActiveDetails])

  // Refresh active session turns, work tree, and recovery whenever activeSessionId or session revision updates.
  const activeRevision = activeSession?.session_revision || ''
  const activeSessionRunHint = activeSession?.active_run_id || ''
  const isReachable = connStatus !== 'error'
  useEffect(() => {
    if (!activeSessionId || !isReachable) {
      if (!activeSessionId) {
        setTurns([])
        setActiveRunId('')
        setProjection(null)
        setActiveRecovery(null)
        setWorkNodes([])
      }
      return
    }
    void refreshActiveDetails(activeSessionId, activeSessionRunHint || undefined)
  }, [activeSessionId, activeRevision, activeSessionRunHint, isReachable, refreshActiveDetails])

  // Subscribe to the active run's SSE event stream (`GET /api/v1/runs/{id}/stream`).
  useEffect(() => {
    if (!activeRunId || !isReachable) return
    let cancelled = false
    setCancelRequestedRunId(prev => (prev === activeRunId ? prev : ''))
    setProjection(createEmptyRunProjection(activeRunId))
    setHasUnreadBelow(false)

    // Hydrate fallback output for already-completed historical turns whose event stream may be compact.
    void client
      .inspectRunResult(activeRunId)
      .then(result => {
        if (cancelled) return
        setProjection(prev => {
          if (!prev || prev.runId !== activeRunId || prev.eventsCount > 0 || prev.text) return prev
          const status = result.status || (result.outcome?.kind === 'completed' ? result.outcome.status : result.outcome?.kind)
          if (!status || !['completed','paused','cancelled','budget_exceeded','failed','refused','truncated'].includes(status)) return prev
          const output = result.outcome?.kind === 'completed' ? result.outcome.output : ''
          return {
            ...prev,
            phase: status === 'refused' || status === 'truncated' ? 'failed' : status as LiveRunProjection['phase'],
            terminalStatus: status as LiveRunProjection['terminalStatus'],
            terminalReason: result.model_failure || result.error ||
              (result.outcome?.kind === 'paused' ? result.outcome.reason :
                result.outcome?.kind === 'completed' ? result.outcome.refusal || result.outcome.stop_reason : null),
            text: output,
            committedText: output,
          }
        })
      })
      .catch(() => {})

    const handle = client.streamRunEvents(activeRunId, {
      after: '0',
      reconnect: true,
      onEvent: envelope => {
        if (cancelled) return
        setProjection(prev => {
          const base = prev && prev.runId === activeRunId ? prev : createEmptyRunProjection(activeRunId)
          return reduceRunEvent(base, envelope)
        })
        if (envelope.event.type === 'run_started') {
          setCancelRequestedRunId('')
        }
        if (
          envelope.event.type === 'tool_started' ||
          envelope.event.type === 'tool_completed' ||
          envelope.event.type === 'terminated' ||
          envelope.event.type === 'finished'
        ) {
          void client
            .inspectRunRecovery(activeRunId)
            .then(rec => {
              if (!cancelled) setActiveRecovery(rec)
            })
            .catch(() => {})
          void Promise.all([
            client.listRunWork(activeRunId, { limit: 64 }).catch(() => null),
            activeSessionIdRef.current
              ? client.listSessionWork(activeSessionIdRef.current, { limit: 64 }).catch(() => null)
              : Promise.resolve(null),
          ]).then(([runWorkPage, sessionWorkPage]) => {
            if (cancelled) return
            setWorkNodes(mergeWorkPages(runWorkPage, sessionWorkPage))
          })
        }
      },
      onError: err => {
        if (cancelled) return
        if (err.status !== 404) {
          setNotice({ text: err.message })
        }
      },
    })

    return () => {
      cancelled = true
      handle.close()
    }
  }, [client, activeRunId, isReachable])

  // Gently poll recovery while a run is actively executing so Stage F live-root child approvals surface immediately.
  useEffect(() => {
    if (!activeRunId || !isRunning || connStatus !== 'connected') return
    const id = window.setInterval(() => {
      void client
        .inspectRunRecovery(activeRunId)
        .then(rec => {
          setActiveRecovery(rec)
          if (activeSessionId) {
            setPendingDecisionSessions(old => {
              const next = new Set(old)
              if (rec.approvals.length > 0 || rec.human_gates.length > 0 || rec.model_retry) {
                next.add(activeSessionId)
              } else if (rec.complete !== false) {
                next.delete(activeSessionId)
              }
              return next
            })
          }
        })
        .catch(() => {})
    }, 2500)
    return () => clearInterval(id)
  }, [client, activeRunId, activeSessionId, isRunning, connStatus])

  // Auto-size composer textarea without ever moving focus or reading scroll.
  useLayoutEffect(() => {
    const el = fieldRef.current
    if (!el) return
    el.style.height = '0px'
    el.style.height = el.scrollHeight + 'px'
  }, [draft, activeSessionId])

  // Restore scroll position on session switch; preserve reading position if user scrolled up!
  useLayoutEffect(() => {
    const el = streamRef.current
    if (!el || !activeSessionId) return
    const saved = scrollMapRef.current[activeSessionId]
    if (saved !== undefined) {
      el.scrollTop = saved
      nearBottomRef.current = el.scrollHeight - el.scrollTop - el.clientHeight < 48
    } else {
      el.scrollTop = el.scrollHeight
      nearBottomRef.current = true
    }
    setHasUnreadBelow(false)
  }, [activeSessionId])

  // Follow live output ONLY when user is already near the bottom; never yank scroll when reading above!
  useLayoutEffect(() => {
    const el = streamRef.current
    if (!el || !projection) return
    if (nearBottomRef.current) {
      el.scrollTop = el.scrollHeight
      setHasUnreadBelow(false)
    } else if (projection.eventsCount > 0) {
      setHasUnreadBelow(true)
    }
  }, [projection?.text, projection?.tools.length, projection?.inputs.length, projection?.eventsCount])

  // Restore composer focus & selection ONLY when closing a modal layer (never on background SSE events!).
  useLayoutEffect(() => {
    if (prevModalRef.current && !modal) {
      const el = fieldRef.current
      if (el) {
        el.focus({ preventScroll: true })
        const len = el.value.length
        const start = Math.min(selectionRef.current.start, len)
        const end = Math.min(selectionRef.current.end, len)
        el.setSelectionRange(start, end)
      }
      const scroller = streamRef.current
      if (scroller && activeSessionId && scrollMapRef.current[activeSessionId] !== undefined) {
        scroller.scrollTop = scrollMapRef.current[activeSessionId]
      }
    }
    prevModalRef.current = modal
  }, [modal, activeSessionId])

  // Auto-dismiss transient calm notices.
  useEffect(() => {
    if (!notice || notice.action === 'settings') return
    const timer = window.setTimeout(() => setNotice(null), 6500)
    return () => clearTimeout(timer)
  }, [notice])

  // Keyboard shortcuts (`Ctrl/⌘ K`, `Esc`).
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (event.isComposing) return
      if ((event.ctrlKey || event.metaKey) && event.code === 'KeyK') {
        event.preventDefault()
        if (modal) setLayers([])
        else openLayer({ type: 'all' })
        return
      }
      if (modal) return
      if (event.key === 'Escape') {
        if (trail.length > 0) {
          const prev = trail.at(-1)!
          setTrail(t => t.slice(0, -1))
          setActiveSessionId(prev)
        }
      }
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [modal, trail])

  const selectSession = (nextId: string) => {
    setLayers([])
    setShowWorkDrawer(false)
    if (nextId === activeSessionId) return
    if (activeSessionId && streamRef.current) {
      scrollMapRef.current[activeSessionId] = streamRef.current.scrollTop
    }
    setTrail(old => {
      const idx = old.lastIndexOf(nextId)
      if (idx >= 0) return old.slice(0, idx)
      return activeSessionId ? [...old, activeSessionId].slice(-24) : old
    })
    setActiveSessionId(nextId)
    setNotice(null)
  }

  const startNewSession = () => {
    setLayers([])
    if (activeSessionId && streamRef.current) {
      scrollMapRef.current[activeSessionId] = streamRef.current.scrollTop
      setTrail(old => [...old, activeSessionId].slice(-24))
    }
    setActiveSessionId('')
    setShowWorkDrawer(false)
    setNotice(null)
    requestAnimationFrame(() => fieldRef.current?.focus({ preventScroll: true }))
  }

  const updateDraft = (value: string) => {
    setDrafts(old => ({ ...old, [draftKey]: value }))
  }

  const rememberSelection = () => {
    const el = fieldRef.current
    if (!el || document.activeElement !== el) return
    selectionRef.current = { start: el.selectionStart, end: el.selectionEnd }
  }

  const submit = async () => {
    const text = draft.trim()
    if (!text || sending) {
      fieldRef.current?.focus({ preventScroll: true })
      return
    }
    setSending(true)
    setNotice(null)
    const existing = pendingSubmitsRef.current[draftKey]
    const idempotencyKey = existing?.payload.idempotency_key || newOperationKey()
    const intent: PendingSubmit = existing ?? (
      activeSessionId && isRunning && activeRunId
        ? { kind: 'input', runId: activeRunId, sessionId: activeSessionId,
            payload: { kind: inflightMode, text, idempotency_key: idempotencyKey } }
        : { kind: 'turn', payload: {
            // Caller chooses a stable session identity so a lost first
            // acknowledgment can be inspected without searching by text.
            session_id: activeSessionId || 'sess-' + idempotencyKey,
            text,
            system: activeSessionId ? undefined : config.system,
            program: activeSessionId ? undefined : config.program,
            approval_mode: activeSessionId ? undefined : config.approvalMode,
            expected_revision: activeSession?.session_revision,
            idempotency_key: idempotencyKey,
          } }
    )
    pendingSubmitsRef.current[draftKey] = intent

    try {
      // A user can request another attempt by submitting again. Always inspect
      // the original receipt first, and only use the exact same payload/key
      // when the read says no receipt exists. Never adopt a later active run.
      if (existing && existing.payload.text !== text) {
        setNotice({ text: '上次发送尚未确认。请先恢复原草稿并核实这次提交，再发送新的内容。' })
        return
      }
      if (intent.kind === 'input') {
        const delivery = existing
          ? await client.inspectInputReceipt(intent.runId, idempotencyKey).catch(error => {
              if (error instanceof NofydError && error.status === 404) {
                return client.sendRunInput(intent.runId, intent.payload)
              }
              throw error
            })
          : await client.sendRunInput(intent.runId, intent.payload)
        if (delivery.envelope.input_id !== idempotencyKey) {
          throw new NofydError('输入回执身份不匹配', 0, 'result_unconfirmed')
        }
        if (delivery.status === 'rejected') {
          delete pendingSubmitsRef.current[draftKey]
          setNotice({ text: delivery.reason || '输入未被接纳，原草稿保留。' })
          return
        }
        delete pendingSubmitsRef.current[draftKey]
        setDrafts(old => old[draftKey]?.trim() === text ? { ...old, [draftKey]: '' } : old)
        setUtterancesBySession(old => ({
          ...old,
          [intent.sessionId]: [
            ...(old[intent.sessionId] || []).filter(item => item.id !== idempotencyKey),
            {
              id: delivery.envelope.input_id || idempotencyKey,
              runId: intent.runId,
              kind: intent.payload.kind === 'steer' ? 'steer' : 'follow_up',
              text,
              at: Date.now(),
              status: delivery.status,
            },
          ],
        }))
        setNotice({ text: delivery.status === 'delivered' ? '输入已送达' : '输入已接纳，等待生效' })
        return
      }

      const receipt = existing
        ? await client.inspectSessionCommand(intent.payload.session_id!, idempotencyKey).catch(error => {
            if (error instanceof NofydError && error.status === 404) {
              return client.sendSession(intent.payload)
            }
            throw error
          })
        : await client.sendSession(intent.payload)
      if (receipt.command_id !== idempotencyKey || receipt.session_id !== intent.payload.session_id) {
        throw new NofydError('会话回执身份不匹配', 0, 'result_unconfirmed')
      }
      if (receipt.phase === 'rejected') {
        delete pendingSubmitsRef.current[draftKey]
        setNotice({ text: typeof receipt.error === 'string' ? receipt.error : receipt.error?.message || '会话请求被拒绝，原草稿保留。' })
        return
      }
      if (!['prepared', 'accepted', 'applied', 'completed'].includes(receipt.phase)) {
        throw new NofydError('会话回执状态尚未确认', 0, 'result_unconfirmed')
      }
      const targetSessionId = receipt.session_id
      delete pendingSubmitsRef.current[draftKey]
      setDrafts(old => old[draftKey]?.trim() === text ? { ...old, [draftKey]: '' } : old)
      setUtterancesBySession(old => ({
        ...old,
        [targetSessionId]: [
          ...(old[targetSessionId] || []).filter(item => item.id !== idempotencyKey),
          {
            id: idempotencyKey,
            runId: receipt.run_id || undefined,
            kind: 'turn',
            text,
            at: Date.now(),
            status: receipt.phase === 'prepared' ? 'pending' : 'delivered',
          },
        ],
      }))
      if (receipt.session) {
        setSessions(old => {
          const exists = old.some(s => s.session_id === receipt.session!.session_id)
          return exists
            ? old.map(s => (s.session_id === receipt.session!.session_id ? receipt.session! : s))
            : [receipt.session!, ...old]
        })
      }
      if (receipt.phase !== 'prepared') {
        setActiveSessionId(targetSessionId)
        if (receipt.run_id) setActiveRunId(receipt.run_id)
      } else {
        // Still prepared, not delivered: retain the original identity for
        // subsequent observation even if no run/session is visible yet.
        pendingSubmitsRef.current[draftKey] = intent
        setDrafts(old => ({ ...old, [draftKey]: text }))
        setNotice({ text: '会话请求已准备，等待回执确认。' })
      }
      nearBottomRef.current = true
      void refreshSessions().catch(() => {})
    } catch (error) {
      if (error instanceof NofydError) {
        if (error.code === 'result_unconfirmed' || error.code === 'busy' || error.code === 'unavailable' ||
            (existing && error.status !== 404 && !error.details?.receipt)) {
          setNotice({ text: '服务端尚未确认这次提交，请保留草稿。再次发送将先检查原回执，不会新建重复请求。' })
          void refreshSessions().catch(() => {})
        } else {
          delete pendingSubmitsRef.current[draftKey]
          if (error.code === 'conflict') {
            setNotice({ text: '会话已被后台更新，已为你刷新状态；原草稿保留在输入框中，确认后可再次发送。' })
            void refreshSessions().catch(() => {})
          } else if (error.status === 401 || error.status === 403 || error.code === 'network_or_cors') {
            setNotice({ text: error.message, action: 'settings' })
          } else {
            setNotice({ text: error.message })
          }
        }
      } else {
        // Unknown observation failure must not silently create a new write.
        setNotice({ text: '发送结果尚未确认，原草稿与请求身份已保留。' })
      }
    } finally {
      setSending(false)
      fieldRef.current?.focus({ preventScroll: true })
    }
  }

  const handleCancelActive = async () => {
    if (!activeRunId) return
    setCancelRequestedRunId(activeRunId)
    try {
      await client.cancelRun(activeRunId)
      setNotice({ text: '已发送停止请求，正在等待执行安全停下…' })
    } catch (error) {
      setCancelRequestedRunId('')
      setNotice({ text: error instanceof Error ? error.message : '停止请求失败' })
    }
  }

  const handleApprove = async (item: PendingApprovalItem, allow: boolean, scope: ApprovalScope) => {
    const targetRoot = activeRunId || item.run_id
    await client.approveTool(targetRoot, item.approval_id, allow, { scope, continueRun: true })
    if (activeSessionId) await refreshActiveDetails(activeSessionId, targetRoot)
    await refreshSessions()
    setNotice({ text: allow ? `已允许 ${item.call.name}` : `已拒绝 ${item.call.name}` })
  }

  const handleAnswerHuman = async (gate: HumanGateItem, value: unknown) => {
    await client.answerHumanGate(gate.root_run_id, gate.gate_id, value)
    if (activeSessionId) await refreshActiveDetails(activeSessionId, gate.root_run_id)
    setNotice({ text: '已提交回复，Nofy 继续推进' })
  }

  const handleRetryModel = async (retry: ModelRetryItem) => {
    if (!activeRunId) return
    await client.retryModel(activeRunId, retry.ticket_id)
    if (activeSessionId) await refreshActiveDetails(activeSessionId, activeRunId)
    setNotice({ text: '已触发重试' })
  }

  const handleCancelWork = async (work: WorkNode) => {
    await client.cancelRun(work.root_run_id, { workId: work.work_id, expectedRevision: work.revision })
    if (activeSessionId) await refreshActiveDetails(activeSessionId, work.root_run_id)
    setNotice({ text: `已请求停止 ${work.name}` })
  }

  const handleBranch = async (sourceSessionId: string, sourceRunId?: string, text?: string) => {
    const source = sessions.find(s => s.session_id === sourceSessionId)
    const receipt = await client.branchSession({
      source_session_id: sourceSessionId,
      source_run_id: sourceRunId,
      text,
      expected_revision: source?.session_revision,
    })
    await refreshSessions()
    selectSession(receipt.session_id)
    if (receipt.run_id) setActiveRunId(receipt.run_id)
    setNotice({ text: '已从此处分出新分支，原会话保持不变' })
  }

  const handleToggleCloseSession = async () => {
    if (!activeSession) return
    const nextAction = activeSession.lifecycle === 'closed' ? 'reopen' : 'close'
    try {
      await client.mutateSession(activeSession.session_id, {
        action: nextAction,
        expected_revision: activeSession.session_revision,
      })
      await refreshSessions()
      setNotice({ text: nextAction === 'close' ? '已标记为完成' : '已重新打开对话' })
    } catch (error) {
      setNotice({ text: error instanceof Error ? error.message : '更新会话状态失败' })
    }
  }

  const handleMutateArchive = async (session: SessionState, archived: boolean) => {
    try {
      await client.mutateSession(session.session_id, {
        action: archived ? 'archive' : 'unarchive',
        expected_revision: session.session_revision,
      })
      await refreshSessions(includeArchivedCache || archived)
      setLayers(all => all.slice(0, -1))
      setNotice({ text: archived ? '已归档会话' : '已恢复会话' })
    } catch (error) {
      setNotice({ text: error instanceof Error ? error.message : '归档操作失败' })
    }
  }

  const handleLogoutDevProxy = async () => {
    try {
      await client.logoutDevProxy()
      setConnStatus('error')
      setConnError('已退出 dev-proxy 会话，请从新启动链接重新进入或切换连接方式。')
    } catch (error) {
      setNotice({ text: error instanceof Error ? error.message : '退出失败' })
    }
  }

  const loadFile = async (file: File) => {
    if (file.size > 256 * 1024 || !/\.(txt|md|markdown)$/i.test(file.name)) {
      setNotice({ text: '请选择不超过 256 KB 的 TXT 或 Markdown 文件' })
      return
    }
    try {
      const value = await file.text()
      if (!value.trim()) {
        setNotice({ text: '这份文件是空的' })
        return
      }
      setDrafts(old => {
        const original = old[draftKey] || ''
        return { ...old, [draftKey]: original + (original ? '\n' : '') + value }
      })
      fieldRef.current?.focus({ preventScroll: true })
    } catch {
      setNotice({ text: '无法读取这份文件' })
    }
  }

  const sessionUtterances = utterancesBySession[activeSessionId] || []
  const presenceActivity =
    (projection?.eventsCount || 0) + draft.length + (isRunning ? 1 : 0)
  const submitLabel = isRunning
    ? inflightMode === 'steer'
      ? '补充到这次'
      : '留给下一步'
    : activeSessionId
      ? '继续说'
      : '开始对话'

  const connPillText =
    connStatus === 'connected'
      ? '实时'
      : connStatus === 'connecting'
        ? '连接中'
        : connStatus === 'reconnecting'
          ? '重连中'
          : '未连接'

  return (
    <div
      className={[
        'workspace',
        activeSessionId ? 'working' : 'starting',
        modal ? 'distant' : '',
        motion ? '' : 'still',
      ].join(' ')}
    >
      <header>
        <div className="brand">
          <img alt="" src={logo} />
          Nofy
        </div>
        <nav aria-label="工作空间">
          {activeSessionId && (
            <button className="icon" onClick={startNewSession} aria-label="新的对话" title="新的对话">
              <SquarePen />
            </button>
          )}
          <button
            className="overview"
            title="查看全局会话与待决定"
            onClick={() => openLayer({ type: 'all' })}
          >
            <Orbit size={18} />
            <span>全局</span>
            {(activeDecisionCount + otherDecisionCount) > 0 && (
              <em className="badge-dot" aria-label="有待决定事项" />
            )}
            <kbd>{apple ? '⌘ K' : 'Ctrl K'}</kbd>
          </button>
          <i className="divider" />
          <button
            className={'conn-pill ' + connStatus}
            onClick={() => openLayer({ type: 'settings' })}
            title="连接状态与偏好"
          >
            <i />
            <span>{connPillText}</span>
          </button>
          <button
            className="icon"
            onClick={() => openLayer({ type: 'settings' })}
            aria-label="偏好与连接"
            title="偏好与连接"
          >
            <SlidersHorizontal />
          </button>
        </nav>
      </header>

      {connStatus === 'error' && connError && (
        <div className="error live-error" role="alert">
          <span>{connError}</span>
          <button onClick={() => openLayer({ type: 'settings' })}>连接设置</button>
        </div>
      )}

      <main>
        {previousSession && (
          <button className="back" onClick={() => selectSession(previousSession.session_id)}>
            <ArrowLeft size={16} />
            {sessionTitle(previousSession, 15)}
          </button>
        )}

        <div className="paper">
          <div className="paper-head">
            <button
              className="being"
              aria-label={activeSessionId ? '查看来路与分支' : '聚焦输入'}
              onClick={() => {
                if (activeSessionId) openLayer({ type: 'history' })
                else fieldRef.current?.focus({ preventScroll: true })
              }}
              tabIndex={activeSessionId ? 0 : -1}
            >
              <Presence motion={motion} compact={!!activeSessionId} activity={presenceActivity} />
            </button>
            {activeSession && (
              <>
                <div className="paper-title-wrap">
                  <span className="paper-name">{sessionTitle(activeSession, 28)}</span>
                  <span className={'status-chip ' + badge.tone}>{badge.label}</span>
                </div>
                <div className="tools">
                  <button onClick={() => void handleBranch(activeSession.session_id)}>
                    <GitBranch /> 分支
                  </button>
                  <button onClick={() => openLayer({ type: 'history' })}>
                    <History /> 来路
                  </button>
                  <button onClick={() => void handleToggleCloseSession()}>
                    {activeSession.lifecycle === 'closed' ? (
                      <>
                        <RotateCcw /> 重开
                      </>
                    ) : (
                      <>
                        <CircleCheck /> 完成
                      </>
                    )}
                  </button>
                </div>
              </>
            )}
          </div>

          {activeSessionId && (
            <div className="live-body" key={activeSessionId}>
              {attachedWork.length > 0 && (
                <div className="work-strip">
                  <button
                    className="work-strip-toggle"
                    aria-expanded={showWorkDrawer}
                    onClick={() => setShowWorkDrawer(open => !open)}
                  >
                    <Terminal size={14} />
                    <span>
                      并行任务 · {attachedWork.length} 项
                      {activeAttachedCount > 0 ? `（${activeAttachedCount} 项推进中）` : ''}
                    </span>
                    {showWorkDrawer ? <ChevronDown size={14} /> : <ChevronRight size={14} />}
                  </button>
                  {showWorkDrawer && (
                    <div className="work-strip-list">
                      {attachedWork.map(node => (
                        <div key={node.work_id} className="work-chip-row">
                          <span className="work-chip-name">
                            {node.name}
                            <small>
                              {node.kind} · {node.status}
                              {node.cancellation_pending ? ' · 已请求停止' : ''}
                              {node.blocked_by ? ` · 等候 ${node.blocked_by.kind}` : ''}
                            </small>
                          </span>
                          {node.actions.includes('cancel') && !node.cancellation_pending && (
                            <button className="soft" onClick={() => void handleCancelWork(node)}>
                              <Square size={12} /> 停止
                            </button>
                          )}
                        </div>
                      ))}
                    </div>
                  )}
                </div>
              )}

              <div
                className="live-stream"
                ref={streamRef}
                onScroll={event => {
                  const el = event.currentTarget
                  scrollMapRef.current[activeSessionId] = el.scrollTop
                  const near = el.scrollHeight - el.scrollTop - el.clientHeight < 48
                  nearBottomRef.current = near
                  if (near && hasUnreadBelow) setHasUnreadBelow(false)
                }}
              >
                {turns.length > 1 && (
                  <button className="prior-turns-hint" onClick={() => openLayer({ type: 'history' })}>
                    <History size={14} /> 此前共有 {turns.length - 1} 轮记录 · 在「来路」查看或分出分支
                  </button>
                )}

                {sessionUtterances.map(item => (
                  <div key={item.id} className={'utterance ' + item.kind}>
                    <div className="utterance-meta">
                      <span>
                        {item.kind === 'steer'
                          ? '补充到这次'
                          : item.kind === 'follow_up'
                            ? '留给下一步'
                            : '你'}
                      </span>
                      {item.kind !== 'turn' && item.status && <small>{item.status}</small>}
                    </div>
                    <p>{item.text}</p>
                  </div>
                ))}

                {projection && (
                  <div className="assistant-turn">
                    {projection.reasoning && (
                      <details className="reasoning-fold">
                        <summary>
                          <Cpu size={14} /> 思考过程（{projection.reasoning.length} 字）
                        </summary>
                        <p>{projection.reasoning}</p>
                      </details>
                    )}

                    {projection.tools.length > 0 && (
                      <div className="tools-activity">
                        {projection.tools.map(tool => {
                          const expanded = expandedToolId === tool.callId
                          return (
                            <div key={tool.callId} className={'tool-entry ' + tool.status}>
                              <button
                                className="tool-entry-head"
                                aria-expanded={expanded}
                                onClick={() => setExpandedToolId(expanded ? '' : tool.callId)}
                              >
                                <Wrench size={13} />
                                <span>{tool.name}</span>
                                <small>
                                  {tool.status === 'running'
                                    ? '执行中…'
                                    : tool.status === 'error'
                                      ? '出错'
                                      : '已完成'}
                                </small>
                                {expanded ? <ChevronDown size={13} /> : <ChevronRight size={13} />}
                              </button>
                              {tool.progress.length > 0 && (
                                <div className="tool-progress-line">{tool.progress.at(-1)}</div>
                              )}
                              {expanded && (
                                <div className="tool-detail">
                                  <small>参数</small>
                                  <pre>{formatSnippet(tool.arguments, 400)}</pre>
                                  {tool.result !== undefined && (
                                    <>
                                      <small>结果</small>
                                      <pre>{formatSnippet(tool.result, 500)}</pre>
                                    </>
                                  )}
                                </div>
                              )}
                            </div>
                          )
                        })}
                      </div>
                    )}

                    {projection.inputs.length > 0 && (
                      <div className="inflight-receipts">
                        {projection.inputs.map(inp => (
                          <span key={inp.inputId} className={'receipt-chip ' + inp.status}>
                            {inp.kind === 'interject' ? '补充' : inp.kind === 'follow_up' ? '下一步' : inp.kind} ·{' '}
                            {inp.status === 'delivered'
                              ? '已生效'
                              : inp.status === 'claimed'
                                ? '已接收'
                                : inp.status === 'rejected'
                                  ? `未采纳${inp.reason ? '：' + inp.reason : ''}`
                                  : '等待生效'}
                          </span>
                        ))}
                      </div>
                    )}

                    {projection.text ? (
                      <div className="assistant-text">{projection.text}</div>
                    ) : isRunning ? (
                      <div className="assistant-quiet">Nofy 正在整理思路…</div>
                    ) : (
                      <div className="assistant-quiet">等待下一句话。</div>
                    )}

                    {projection.terminalStatus &&
                      projection.terminalStatus !== 'completed' &&
                      projection.terminalStatus !== 'paused' && (
                        <div className="terminal-note">
                          本轮状态：{projection.terminalStatus}
                          {projection.terminalReason ? ` · ${formatSnippet(projection.terminalReason, 160)}` : ''}
                        </div>
                      )}
                  </div>
                )}
              </div>
            </div>
          )}
        </div>

        <section className="dock">
          <div className="shelf" aria-live="polite">
            {activeDecisionCount > 0 ? (
              <div className="notice decision-cue">
                <button className="lead" onClick={() => openLayer({ type: 'decisions' })}>
                  <AlertCircle size={16} />
                  <span>
                    等你决定 ·{' '}
                    {activeRecovery?.approvals.length
                      ? `${activeRecovery.approvals.length} 项授权`
                      : activeRecovery?.human_gates.length
                        ? `${activeRecovery.human_gates.length} 项回复`
                        : '模型重试'}
                  </span>
                  <ChevronRight size={14} />
                </button>
              </div>
            ) : notice ? (
              <div className="notice">
                {notice.action ? (
                  <button
                    className="lead"
                    onClick={() => {
                      const target = notice.action!
                      setNotice(null)
                      openLayer({ type: target })
                    }}
                  >
                    <span>{notice.text}</span>
                    <ChevronRight size={14} />
                  </button>
                ) : (
                  <span>{notice.text}</span>
                )}
                <button className="icon" onClick={() => setNotice(null)} aria-label="收起提示">
                  <X />
                </button>
              </div>
            ) : hasUnreadBelow ? (
              <button
                className="tucked unread-cue"
                onClick={() => {
                  if (streamRef.current) {
                    streamRef.current.scrollTop = streamRef.current.scrollHeight
                    nearBottomRef.current = true
                    setHasUnreadBelow(false)
                  }
                }}
              >
                <ArrowDown size={14} /> 有新进展
              </button>
            ) : otherDecisionCount > 0 ? (
              <button className="tucked decision-other" onClick={() => openLayer({ type: 'all' })}>
                <AlertCircle size={14} /> 另有 {otherDecisionCount} 条对话等你决定 <ChevronRight size={14} />
              </button>
            ) : sessions.length > 0 && !activeSessionId ? (
              <button className="tucked" onClick={() => openLayer({ type: 'all' })}>
                <Orbit size={15} /> 最近对话 · {sessions.length} <ChevronRight size={14} />
              </button>
            ) : null}
          </div>

          <div
            className="composer"
            onClick={event => {
              if (event.target === event.currentTarget) fieldRef.current?.focus({ preventScroll: true })
            }}
            onDragOver={event => event.preventDefault()}
            onDrop={event => {
              if (!event.dataTransfer.files.length) return
              event.preventDefault()
              void loadFile(event.dataTransfer.files[0])
            }}
          >
            <textarea
              ref={fieldRef}
              aria-label={isRunning ? '插话或补充要求' : activeSessionId ? '继续对话' : '说说你的想法'}
              rows={1}
              value={draft}
              placeholder={
                isRunning
                  ? inflightMode === 'steer'
                    ? '推进中：可以直接插话调整方向，不打断你的草稿…'
                    : '推进中：记下等这一步完成后再做的事…'
                  : activeSessionId
                    ? '接着说…'
                    : '在想什么？直接说即可开启对话'
              }
              onFocus={rememberSelection}
              onSelect={rememberSelection}
              onChange={event => {
                rememberSelection()
                updateDraft(event.target.value)
              }}
              onKeyDown={event => {
                if (event.key !== 'Enter' || event.nativeEvent.isComposing || event.keyCode === 229 || event.shiftKey) return
                event.preventDefault()
                void submit()
              }}
            />
            <div className="bar">
              <input
                hidden
                ref={attachRef}
                type="file"
                accept=".txt,.md,.markdown"
                onChange={event => {
                  const file = event.target.files?.[0]
                  if (file) void loadFile(file)
                  event.target.value = ''
                }}
              />
              <button
                className="icon add"
                title="带入文本文件 (.txt, .md)"
                aria-label="带入文本文件"
                onClick={() => attachRef.current?.click()}
              >
                <Plus />
              </button>

              {isRunning && (
                <>
                  <i className="divider" />
                  <div className="intent-switch" role="radiogroup" aria-label="插话方式">
                    <button
                      type="button"
                      role="radio"
                      aria-checked={inflightMode === 'steer'}
                      className={inflightMode === 'steer' ? 'active' : ''}
                      onClick={() => setInflightMode('steer')}
                    >
                      补充到这次
                    </button>
                    <button
                      type="button"
                      role="radio"
                      aria-checked={inflightMode === 'follow_up'}
                      className={inflightMode === 'follow_up' ? 'active' : ''}
                      onClick={() => setInflightMode('follow_up')}
                    >
                      留给下一步
                    </button>
                  </div>
                  <button
                    type="button"
                    className="stop-btn"
                    disabled={cancelRequestedRunId === activeRunId}
                    onClick={() => void handleCancelActive()}
                  >
                    <Square size={12} />
                    {cancelRequestedRunId === activeRunId ? '已请求停止' : '停止'}
                  </button>
                </>
              )}

              <div className="spacer" />
              {draft.trim() && (
                <span className="action-text">
                  {submitLabel}
                  <CornerDownLeft size={13} />
                </span>
              )}
              <button
                className="send"
                title={submitLabel}
                aria-label={submitLabel}
                disabled={!draft.trim() || sending}
                onClick={() => void submit()}
              >
                <ArrowUp strokeWidth={2.25} />
              </button>
            </div>
          </div>
        </section>
      </main>

      {layers.map((layer, index) => (
        <LiveLayers
          key={layer.type}
          stack={layers.slice(0, index + 1)}
          client={client}
          config={config}
          motion={motion}
          sessions={sessions}
          activeSessionId={activeSessionId}
          activeRecovery={activeRecovery}
          pendingDecisionSessions={pendingDecisionSessions}
          workNodes={workNodes}
          open={openLayer}
          close={closeLayer}
          selectSession={selectSession}
          startNewSession={startNewSession}
          refreshSessions={refreshSessions}
          onApprove={handleApprove}
          onAnswerHuman={handleAnswerHuman}
          onRetryModel={handleRetryModel}
          onCancelWork={handleCancelWork}
          onBranch={handleBranch}
          onMutateArchive={handleMutateArchive}
          onApplyConnection={onApplyConnection}
          onLogoutDevProxy={handleLogoutDevProxy}
          onToggleMotion={onToggleMotion}
        />
      ))}
    </div>
  )
}
