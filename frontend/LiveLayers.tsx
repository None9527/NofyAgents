import { useEffect, useRef, useState } from 'react'
import {
  AlertCircle,
  ArrowLeft,
  ArrowUpRight,
  Check,
  CheckCircle2,
  ChevronRight,
  Circle,
  CornerDownLeft,
  GitBranch,
  History,
  Layers as LayersIcon,
  Orbit,
  RefreshCw,
  RotateCcw,
  Search,
  ShieldCheck,
  ShieldOff,
  Square,
  SquarePen,
  X,
} from 'lucide-react'
import { ConnectionSettings } from './ConnectionSettings.tsx'
import { ThoughtLayer } from './Layers.tsx'
import {
  classifySessionsByAttention,
  groupPendingApprovals,
  offeredApprovalScopes,
  type ApprovalScope,
  type ConnectionConfig,
  type HumanGateItem,
  type ModelRetryItem,
  type NofydClient,
  type PendingApprovalItem,
  type RunRecoveryView,
  type RunResultView,
  type SessionState,
  type SessionTreeResponse,
  type SessionTurn,
  type WorkNode,
} from './nofyd.ts'
import { shortTitle } from './text.ts'

export type LiveLayer =
  | { type: 'all' | 'decisions' | 'history' | 'settings' }
  | { type: 'peek'; sessionId: string }

interface LiveLayersProps {
  stack: LiveLayer[]
  client: NofydClient
  config: ConnectionConfig
  motion: boolean
  sessions: SessionState[]
  activeSessionId: string
  activeRecovery: RunRecoveryView | null
  pendingDecisionSessions: Set<string>
  workNodes: WorkNode[]
  open: (layer: LiveLayer) => void
  close: () => void
  selectSession: (sessionId: string) => void
  startNewSession: () => void
  refreshSessions: (includeArchived?: boolean) => Promise<void>
  onApprove: (item: PendingApprovalItem, allow: boolean, scope: ApprovalScope) => Promise<void>
  onAnswerHuman: (gate: HumanGateItem, value: unknown) => Promise<void>
  onRetryModel: (retry: ModelRetryItem) => Promise<void>
  onCancelWork: (work: WorkNode) => Promise<void>
  onBranch: (sourceSessionId: string, sourceRunId?: string, text?: string) => Promise<void>
  onMutateArchive: (session: SessionState, archived: boolean) => Promise<void>
  onApplyConnection: (next: ConnectionConfig) => void
  onLogoutDevProxy: () => Promise<void>
  onToggleMotion: () => void
}

function when(time: number) {
  return new Intl.DateTimeFormat('zh-CN', {
    month: 'numeric',
    day: 'numeric',
    hour: '2-digit',
    minute: '2-digit',
  }).format(new Date(time))
}

function sessionLabel(session: SessionState, limit = 36): string {
  const raw = session.display_name?.trim() || `${session.program || session.system} · ${session.session_id.slice(-8)}`
  return shortTitle(raw, limit)
}

function scopeLabel(scope: ApprovalScope): string {
  switch (scope) {
    case 'once':
      return '仅这次允许'
    case 'root':
      return '本次任务内允许'
    case 'session':
      return '当前对话内允许'
    case 'workspace':
      return '当前工作区内允许'
  }
}

function formatJsonPreview(value: unknown, maxLen = 280): string {
  if (value === null || value === undefined) return ''
  try {
    const raw = typeof value === 'string' ? value : JSON.stringify(value, null, 2)
    return raw.length > maxLen ? raw.slice(0, maxLen) + '…' : raw
  } catch {
    return String(value)
  }
}

function LiveOverview(props: LiveLayersProps) {
  const { sessions, activeSessionId, pendingDecisionSessions, open, selectSession, startNewSession, refreshSessions } = props
  const [query, setQuery] = useState('')
  const [includeArchived, setIncludeArchived] = useState(false)
  const [refreshing, setRefreshing] = useState(false)
  const [index, setIndex] = useState(0)
  const listRef = useRef<HTMLDivElement>(null)

  const filter = query.trim().toLocaleLowerCase()
  const filtered = sessions.filter(session => {
    if (!includeArchived && session.archived) return false
    if (!filter) return true
    const haystack = [
      session.display_name || '',
      session.session_id,
      session.system,
      session.program,
      session.lifecycle,
      ...Object.values(session.labels || {}),
    ]
      .join('\n')
      .toLocaleLowerCase()
    return haystack.includes(filter)
  })

  const classified = classifySessionsByAttention(filtered, pendingDecisionSessions, activeSessionId)
  const groups: [string, SessionState[]][] = [
    ['等你决定', classified.needsDecision],
    ['正在推进', classified.inProgress],
    ['眼前', classified.focused],
    ['最近对话', classified.recent],
    ['已完成 / 已归档', classified.completed],
  ]
  const results = groups.flatMap(group => group[1])

  useEffect(() => {
    listRef.current?.querySelector('.picked')?.scrollIntoView({ block: 'nearest' })
  }, [index, query])

  const triggerRefresh = async (nextArchived = includeArchived) => {
    setRefreshing(true)
    try {
      await refreshSessions(nextArchived)
    } finally {
      setRefreshing(false)
    }
  }

  return (
    <>
      <div className="search">
        <Search size={17} />
        <input
          placeholder="搜索会话标题、标识或程序名"
          data-focus=""
          aria-label="搜索全部会话"
          value={query}
          onChange={event => {
            setQuery(event.target.value)
            setIndex(0)
          }}
          onKeyDown={event => {
            if (event.nativeEvent.isComposing || !results.length) return
            if (event.key === 'Enter') selectSession(results[index].session_id)
            if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
              event.preventDefault()
              setIndex((index + (event.key === 'ArrowDown' ? 1 : -1) + results.length) % results.length)
            }
          }}
        />
        {query && (
          <button
            className="icon"
            aria-label="清除搜索"
            onClick={() => {
              setQuery('')
              setIndex(0)
            }}
          >
            <X />
          </button>
        )}
      </div>

      <div className="overview-bar">
        <button className="soft" onClick={startNewSession}>
          <SquarePen size={14} /> 新对话
        </button>
        <button
          className="soft"
          aria-pressed={includeArchived}
          onClick={() => {
            const next = !includeArchived
            setIncludeArchived(next)
            void triggerRefresh(next)
          }}
        >
          {includeArchived ? '隐藏已归档' : '显示已归档'}
        </button>
        <button className="soft" disabled={refreshing} onClick={() => void triggerRefresh()}>
          <RefreshCw size={14} className={refreshing ? 'spin' : ''} /> 刷新
        </button>
      </div>

      <div className="scroll-list" ref={listRef}>
        {groups.map(([name, entries]) =>
          entries.length > 0 ? (
            <div key={name}>
              <h3>
                {name} <span>{entries.length}</span>
              </h3>
              {entries.map(session => {
                const picked = results[index] === session
                const waitingMe = pendingDecisionSessions.has(session.session_id)
                return (
                  <div key={session.session_id} className={'result' + (picked ? ' picked' : '')}>
                    <button className="result-text" onClick={() => selectSession(session.session_id)}>
                      {waitingMe ? (
                        <AlertCircle className="warn-icon" />
                      ) : session.archived || session.lifecycle === 'closed' ? (
                        <CheckCircle2 />
                      ) : session.session_id === activeSessionId ? (
                        <Orbit />
                      ) : (
                        <Circle />
                      )}
                      <span>
                        <strong>{sessionLabel(session, 42)}</strong>
                        <small>
                          {session.busy ? '推进中 · ' : ''}
                          {session.program} · {when(session.created_at_ms)}
                        </small>
                      </span>
                      {picked && <CornerDownLeft size={14} />}
                    </button>
                    <button
                      className="glance"
                      onClick={() => open({ type: 'peek', sessionId: session.session_id })}
                    >
                      看一眼
                    </button>
                  </div>
                )
              })}
            </div>
          ) : null,
        )}
        {!results.length && (
          <p className="empty">{query ? '没有匹配的会话' : '还没有已连接的对话，直接说一句话即可开始'}</p>
        )}
      </div>
    </>
  )
}

function LiveDecisions({
  activeRecovery,
  onApprove,
  onAnswerHuman,
  onRetryModel,
}: Pick<LiveLayersProps, 'activeRecovery' | 'onApprove' | 'onAnswerHuman' | 'onRetryModel'>) {
  const [busyId, setBusyId] = useState('')
  const [error, setError] = useState('')
  const [gateAnswers, setGateAnswers] = useState<Record<string, string>>({})

  if (!activeRecovery) {
    return <p className="empty">尚未读取到恢复状态。</p>
  }

  const groups = groupPendingApprovals(activeRecovery.approvals)
  const hasAnything =
    groups.length > 0 || activeRecovery.human_gates.length > 0 || Boolean(activeRecovery.model_retry)

  if (!hasAnything) {
    return <p className="empty">{activeRecovery.complete === false ? '恢复状态尚未全部核实，请等待重新读取。' : '所有待决定事项已处理完成。'}</p>
  }

  const handleApproval = async (item: PendingApprovalItem, allow: boolean, scope: ApprovalScope) => {
    setBusyId(item.approval_id)
    setError('')
    try {
      await onApprove(item, allow, scope)
    } catch (err) {
      setError(err instanceof Error ? err.message : '提交授权决定失败')
    } finally {
      setBusyId('')
    }
  }

  const handleHuman = async (gate: HumanGateItem) => {
    setBusyId(gate.gate_id)
    setError('')
    try {
      const raw = (gateAnswers[gate.gate_id] ?? '').trim()
      let value: unknown = raw
      if (raw.startsWith('{') || raw.startsWith('[') || raw === 'true' || raw === 'false' || /^-?\d+(?:\.\d+)?$/.test(raw)) {
        try {
          value = JSON.parse(raw)
        } catch {
          value = raw
        }
      }
      await onAnswerHuman(gate, value)
    } catch (err) {
      setError(err instanceof Error ? err.message : '提交人工回复失败')
    } finally {
      setBusyId('')
    }
  }

  const handleRetry = async (retry: ModelRetryItem) => {
    setBusyId(retry.ticket_id)
    setError('')
    try {
      await onRetryModel(retry)
    } catch (err) {
      setError(err instanceof Error ? err.message : '重试请求失败')
    } finally {
      setBusyId('')
    }
  }

  return (
    <div className="scroll-list decisions-list">
      {error && (
        <div className="probe-result fail" role="alert">
          <AlertCircle size={15} />
          <span>{error}</span>
        </div>
      )}

      {groups.map(group => (
        <div key={group.key} className="decision-group">
          <div className="decision-group-head">
            <strong>{group.toolName}</strong>
            <span>{group.items.length > 1 ? `${group.items.length} 项需分别确认` : '等待授权'}</span>
          </div>
          {group.memoryNote && group.memoryNote !== 'not_offered' && (
            <small className="decision-note">授权说明：{group.memoryNote}</small>
          )}
          {group.items.map(item => {
            const scopes = offeredApprovalScopes(item)
            const isChild = item.run_id !== activeRecovery.run_id
            const disabled = busyId === item.approval_id
            return (
              <div key={item.approval_id} className="decision-card">
                <div className="decision-meta">
                  <span>{isChild ? `附属任务 · ${item.run_id.slice(-10)}` : `步骤 #${item.step}`}</span>
                  <code>{item.approval_id}</code>
                </div>
                <pre className="code-preview">{formatJsonPreview(item.call.arguments, 360)}</pre>
                <div className="decision-buttons">
                  {scopes.map(scope => (
                    <button
                      key={scope}
                      className={scope === 'once' ? 'primary' : 'soft'}
                      disabled={disabled}
                      onClick={() => void handleApproval(item, true, scope)}
                    >
                      <ShieldCheck size={14} />
                      {scopeLabel(scope)}
                    </button>
                  ))}
                  <button
                    className="soft danger-soft"
                    disabled={disabled}
                    onClick={() => void handleApproval(item, false, 'once')}
                  >
                    <ShieldOff size={14} />
                    拒绝
                  </button>
                </div>
              </div>
            )
          })}
        </div>
      ))}

      {activeRecovery.human_gates.map(gate => (
        <div key={gate.gate_id} className="decision-group">
          <div className="decision-group-head">
            <strong>等待你的回复</strong>
            <code>{gate.gate_id}</code>
          </div>
          <pre className="code-preview">{formatJsonPreview(gate.expected_request, 360)}</pre>
          <textarea
            className="gate-input"
            rows={2}
            placeholder="输入你的决定或 JSON 内容…"
            value={gateAnswers[gate.gate_id] ?? ''}
            onChange={event => setGateAnswers(old => ({ ...old, [gate.gate_id]: event.target.value }))}
          />
          <div className="decision-buttons">
            <button
              className="primary"
              disabled={busyId === gate.gate_id || !(gateAnswers[gate.gate_id] ?? '').trim()}
              onClick={() => void handleHuman(gate)}
            >
              <Check size={14} /> 提交回复
            </button>
          </div>
        </div>
      ))}

      {activeRecovery.model_retry && (
        <div className="decision-group">
          <div className="decision-group-head">
            <strong>模型调用可重试</strong>
            <code>{activeRecovery.model_retry.ticket_id}</code>
          </div>
          <small className="decision-note">上次模型调用未能完成，可直接从中断点继续，无需重发原话。</small>
          <div className="decision-buttons">
            <button
              className="primary"
              disabled={busyId === activeRecovery.model_retry.ticket_id}
              onClick={() => void handleRetry(activeRecovery.model_retry!)}
            >
              <RotateCcw size={14} /> 继续重试
            </button>
          </div>
        </div>
      )}
    </div>
  )
}

function LiveLineage({
  client,
  session,
  workNodes,
  selectSession,
  onBranch,
  onCancelWork,
}: {
  client: NofydClient
  session: SessionState
  workNodes: WorkNode[]
  selectSession: (id: string) => void
  onBranch: (sourceSessionId: string, sourceRunId?: string, text?: string) => Promise<void>
  onCancelWork: (work: WorkNode) => Promise<void>
}) {
  const [tree, setTree] = useState<SessionTreeResponse | null>(null)
  const [turns, setTurns] = useState<SessionTurn[]>([])
  const [expandedRun, setExpandedRun] = useState<string>('')
  const [runResults, setRunResults] = useState<Record<string, RunResultView>>({})
  const [branchPrompt, setBranchPrompt] = useState('')
  const [loading, setLoading] = useState(true)
  const [branching, setBranching] = useState(false)
  const [error, setError] = useState('')

  useEffect(() => {
    const controller = new AbortController()
    setLoading(true)
    setError('')
    Promise.all([
      client.inspectSessionTree(session.session_id, controller.signal),
      client.inspectSessionTurns(session.session_id, { limit: 50 }, controller.signal),
    ])
      .then(([treeRes, turnsRes]) => {
        setTree(treeRes)
        setTurns(turnsRes.turns)
      })
      .catch(err => {
        if (!controller.signal.aborted) {
          setError(err instanceof Error ? err.message : '无法加载来路信息')
        }
      })
      .finally(() => {
        if (!controller.signal.aborted) setLoading(false)
      })
    return () => controller.abort()
  }, [client, session.session_id])

  const inspectTurn = async (runId: string) => {
    if (expandedRun === runId) {
      setExpandedRun('')
      return
    }
    setExpandedRun(runId)
    if (runResults[runId]) return
    try {
      const result = await client.inspectRunResult(runId)
      setRunResults(old => ({ ...old, [runId]: result }))
    } catch {
      // Non-fatal: turn may still be queued without a final result snapshot.
    }
  }

  const createBranch = async (sourceRunId?: string) => {
    setBranching(true)
    setError('')
    try {
      await onBranch(session.session_id, sourceRunId, branchPrompt.trim() || undefined)
    } catch (err) {
      setError(err instanceof Error ? err.message : '创建分支失败')
    } finally {
      setBranching(false)
    }
  }

  return (
    <div className="scroll-list history">
      {error && (
        <div className="probe-result fail" role="alert">
          <AlertCircle size={15} />
          <span>{error}</span>
        </div>
      )}

      <h3>当前会话出处</h3>
      <div className="meta-grid">
        <div>
          <small>会话标识</small>
          <code>{session.session_id}</code>
        </div>
        <div>
          <small>运行目标</small>
          <code>
            {session.system} / {session.program}
          </code>
        </div>
        <div>
          <small>修订版本</small>
          <code>rev {session.session_revision}</code>
        </div>
        <div>
          <small>发布版本</small>
          <code>{session.release.slice(0, 14)}</code>
        </div>
      </div>

      <h3>从这里分出一条新思路</h3>
      <div className="branch-box">
        <input
          placeholder="可选：给新分支补上一句新方向…"
          value={branchPrompt}
          onChange={event => setBranchPrompt(event.target.value)}
        />
        <button className="soft" disabled={branching} onClick={() => void createBranch()}>
          <GitBranch size={14} /> {branching ? '创建中…' : '创建分支'}
        </button>
      </div>

      {loading && <p className="empty">正在查来路…</p>}

      {tree && (
        <>
          <h3>分支脉络</h3>
          <button
            className="line-button"
            onClick={() => selectSession(tree.root_session_id)}
            disabled={tree.root_session_id === session.session_id}
          >
            <Orbit size={15} />
            <span>
              源头会话 · {tree.root_session_id.slice(-12)}
              {tree.root_session_id === session.session_id ? '（当前）' : ''}
            </span>
            <ChevronRight size={14} />
          </button>
          {tree.branches.map(branch => (
            <button
              key={branch.session_id}
              className="line-button"
              onClick={() => selectSession(branch.session_id)}
              disabled={branch.session_id === session.session_id}
            >
              <GitBranch size={15} />
              <span>
                {branch.session_id.slice(-12)} · 自 {branch.source_run_id.slice(-8)} 第 {branch.through_message} 条分出
                {branch.session_id === session.session_id ? '（当前）' : ''}
              </span>
              <ChevronRight size={14} />
            </button>
          ))}
          <small className="decision-note">
            已有外部影响：{tree.rewind_effects} · 预算独立核算
          </small>
        </>
      )}

      {turns.length > 0 && (
        <>
          <h3>执行轮次 ({turns.length})</h3>
          {[...turns].reverse().map(turn => {
            const open = expandedRun === turn.run_id
            const result = runResults[turn.run_id]
            return (
              <div key={turn.run_id}>
                <button
                  className="line-button"
                  aria-expanded={open}
                  onClick={() => void inspectTurn(turn.run_id)}
                >
                  <History size={15} />
                  <span>
                    第 {turn.sequence} 轮 · {turn.status} · {when(turn.admitted_at_ms)}
                  </span>
                  <ChevronRight size={14} />
                </button>
                {open && (
                  <div className="revision">
                    <small>run_id: {turn.run_id}</small>
                    {result?.outcome?.kind === 'completed' && (
                      <p>{shortTitle(result.outcome.output, 220) || '（无文本输出）'}</p>
                    )}
                    {result?.error && <p className="err-text">{result.error}</p>}
                    <button
                      className="soft"
                      disabled={branching}
                      onClick={() => void createBranch(turn.run_id)}
                    >
                      <GitBranch size={14} /> 从这一轮分出分支
                    </button>
                  </div>
                )}
              </div>
            )
          })}
        </>
      )}

      {workNodes.length > 0 && (
        <>
          <h3>附属与后台工作 ({workNodes.length})</h3>
          {workNodes.map(node => (
            <div key={node.work_id} className="work-row">
              <div className="work-row-info">
                <strong>{node.name}</strong>
                <small>
                  {node.kind} · {node.status}
                  {node.cancellation_pending ? ' · 已请求停止' : ''}
                  {node.blocked_by ? ` · 阻塞: ${node.blocked_by.kind}` : ''}
                </small>
              </div>
              {node.actions.includes('cancel') && !node.cancellation_pending && (
                <button className="soft" onClick={() => void onCancelWork(node)}>
                  <Square size={12} /> 停止
                </button>
              )}
            </div>
          ))}
        </>
      )}
    </div>
  )
}

function LivePeek({
  client,
  session,
  isPendingDecision,
  selectSession,
  onMutateArchive,
}: {
  client: NofydClient
  session: SessionState
  isPendingDecision: boolean
  selectSession: (id: string) => void
  onMutateArchive: (session: SessionState, archived: boolean) => Promise<void>
}) {
  const [preview, setPreview] = useState<string>('')
  const [loading, setLoading] = useState(true)

  useEffect(() => {
    const controller = new AbortController()
    const runId = session.active_run_id || session.root_run_id
    if (!runId) {
      setLoading(false)
      return
    }
    client
      .inspectRunStatus(runId, controller.signal)
      .then(status => {
        setPreview(status.execution?.output?.preview || status.execution?.error || '')
      })
      .catch(() => {
        setPreview('')
      })
      .finally(() => {
        if (!controller.signal.aborted) setLoading(false)
      })
    return () => controller.abort()
  }, [client, session.active_run_id, session.root_run_id])

  return (
    <>
      <div className="scroll-list preview">
        <small>
          {isPendingDecision ? '等你决定 · ' : session.busy ? '推进中 · ' : ''}
          {session.system} / {session.program} · {when(session.created_at_ms)}
        </small>
        <p>{sessionLabel(session, 80)}</p>
        {loading ? (
          <small>读取最近进展…</small>
        ) : preview ? (
          <blockquote>{preview}</blockquote>
        ) : (
          <small>暂无已落盘的输出摘要。</small>
        )}
      </div>
      <div className="actions">
        <button className="soft" onClick={() => void onMutateArchive(session, !session.archived)}>
          <LayersIcon size={15} /> {session.archived ? '取消归档' : '归档'}
        </button>
        <button className="primary" onClick={() => selectSession(session.session_id)}>
          展开 <ArrowUpRight size={15} />
        </button>
      </div>
    </>
  )
}

export function LiveLayers(props: LiveLayersProps) {
  const { stack, close, sessions, activeSessionId } = props
  const layer = stack.at(-1)!
  const titles: Record<LiveLayer['type'], string> = {
    all: '全局',
    decisions: '等你决定',
    history: '来路与分支',
    settings: '偏好与连接',
    peek: '看一眼',
  }
  const activeSession = sessions.find(s => s.session_id === activeSessionId) || null
  const peekSession = layer.type === 'peek' ? sessions.find(s => s.session_id === layer.sessionId) || null : null

  return (
    <ThoughtLayer
      label={titles[layer.type]}
      dismiss={close}
      back={stack.length > 1 ? close : undefined}
      key={layer.type}
    >
      {layer.type === 'all' && <LiveOverview {...props} />}
      {layer.type === 'decisions' && (
        <LiveDecisions
          activeRecovery={props.activeRecovery}
          onApprove={props.onApprove}
          onAnswerHuman={props.onAnswerHuman}
          onRetryModel={props.onRetryModel}
        />
      )}
      {layer.type === 'history' && activeSession && (
        <LiveLineage
          client={props.client}
          session={activeSession}
          workNodes={props.workNodes}
          selectSession={props.selectSession}
          onBranch={props.onBranch}
          onCancelWork={props.onCancelWork}
        />
      )}
      {layer.type === 'peek' && peekSession && (
        <LivePeek
          client={props.client}
          session={peekSession}
          isPendingDecision={props.pendingDecisionSessions.has(peekSession.session_id)}
          selectSession={props.selectSession}
          onMutateArchive={props.onMutateArchive}
        />
      )}
      {layer.type === 'settings' && (
        <div className="scroll-list preferences">
          <ConnectionSettings
            config={props.config}
            csrfToken={props.client.getCsrfToken()}
            onApply={props.onApplyConnection}
            onLogoutDevProxy={props.onLogoutDevProxy}
          />
          <button
            className="setting"
            role="switch"
            aria-checked={props.motion}
            onClick={props.onToggleMotion}
          >
            <span>
              动态效果
              <small>跟随实时响应轻微呼吸，遵循系统的减少动态效果设置。</small>
            </span>
            <i />
          </button>
          <h3>快捷键</h3>
          {[
            [<Orbit key="all" />, '全局会话与待决定', 'Ctrl / ⌘ K'],
            [<CornerDownLeft key="nl" />, '输入框内换行', 'Shift Enter'],
            [<ArrowLeft key="esc" />, '收起浮层或返回上一会话', 'Esc'],
          ].map(([icon, label, key]) => (
            <div className="shortcut" key={String(label)}>
              {icon}
              <span>{label}</span>
              <kbd>{key}</kbd>
            </div>
          ))}
        </div>
      )}
    </ThoughtLayer>
  )
}
