// Typed client, fetch-based SSE reader, and stream state projection for live `nofyd`
// (`nofy.kernel` HTTP + SSE + optional `nofyd dev-proxy` BFF cookie/CSRF auth).

export type ConnectionMode = 'offline' | 'live'
export type AuthMode = 'proxy' | 'dev-proxy' | 'direct'
export type ApprovalMode = 'ask' | 'auto' | 'full_access'
export type ApprovalScope = 'once' | 'root' | 'session' | 'workspace'
export type RunInputKind = 'steer' | 'follow_up' | 'host_tool'
export type RunControlAction =
  | 'cancel'
  | 'resume'
  | 'approve'
  | 'human'
  | 'retry_model'
  | 'reconcile'
  | 'amend_budget'
  | 'abandon'
export type SessionMutateAction =
  | 'metadata'
  | 'close'
  | 'reopen'
  | 'archive'
  | 'unarchive'
  | 'reconfigure'
  | 'pin_release'
export type RunTerminalStatus =
  | 'completed'
  | 'refused'
  | 'truncated'
  | 'paused'
  | 'cancelled'
  | 'budget_exceeded'
  | 'failed'

export interface ConnectionConfig {
  mode: ConnectionMode
  authMode: AuthMode
  endpoint: string
  token: string
  system?: string
  program?: string
  approvalMode?: ApprovalMode
}

export const connectionStorageKey = 'nofy.frontend.connection.v1'
export const tokenSessionKey = 'nofy.frontend.token.v1'

export const defaultConnectionConfig: ConnectionConfig = {
  mode: 'offline',
  authMode: 'proxy',
  endpoint: 'http://127.0.0.1:7331',
  token: '',
}

export interface ErrorEnvelopePayload {
  error?: {
    code?: string
    message?: string
    details?: Record<string, unknown>
  }
}

export class NofydError extends Error {
  readonly status: number
  readonly code: string
  readonly details?: Record<string, unknown>

  constructor(message: string, status: number, code: string, details?: Record<string, unknown>) {
    super(message)
    this.name = 'NofydError'
    this.status = status
    this.code = code
    this.details = details
  }
}

export interface ProtocolDiscovery {
  protocol: string
  contract_revision: string
  transports: string[]
  scopes?: string[]
  authentication?: {
    scheme: string
    header: string
    token_in_url: boolean
    scope_authority: string
  }
  events?: {
    stream: string
    wait: string
    cursor_max: string
    resume_header: string
    sse_event: string
    sse_error_event: string
  }
  workspace_changes?: {
    stream: string
    sse_event: string
    topics: string[]
  }
  capabilities?: Record<string, unknown>
}

export interface SessionState {
  session_id: string
  revision: string
  session_revision: string
  policy_revision: string
  display_name: string | null
  labels: Record<string, string>
  lifecycle: string
  archived: boolean
  busy: boolean
  has_queued_input: boolean
  root_run_id: string
  budget_root_run_id: string
  thread_id: string
  system: string
  program: string
  release: string
  agent_name: string
  pin_mode: { mode: 'follow_active' } | { mode: 'pinned'; release: string } | string
  created_at_ms: number
  active_run_id: string | null
  policy: unknown
}

export interface SessionListResponse {
  sessions: SessionState[]
  next_cursor: string | null
}

export interface SessionSendInput {
  session_id?: string
  text?: string
  attachments?: unknown[]
  parameters?: unknown
  system?: string
  release?: string
  program?: string
  run_id?: string
  thread_id?: string
  labels?: Record<string, string>
  approval_mode?: ApprovalMode
  expected_revision?: string
  idempotency_key?: string
}

export interface SessionReceipt {
  session_id: string
  command_id: string
  operation: string
  request_digest?: string
  phase: string
  revision?: string | null
  session_revision?: string | null
  policy_revision?: string | null
  session?: SessionState | null
  run_id?: string | null
  error?: string | { code: string; message: string } | null
  created?: boolean
  binding?: unknown
}

export interface SessionTurn {
  sequence: number
  run_id: string
  submission_digest: string
  admitted_at_ms: number
  status: string
}

export interface SessionTurnsResponse {
  session_id: string
  turns: SessionTurn[]
  next_cursor: string | null
}

export interface SessionBranch {
  protocol: string
  session_id: string
  parent_session_id: string
  source_run_id: string
  source_revision: number
  through_message: number
  source_execution_digest: string
  seed_digest: string
  command_id: string
  root_run_id: string
  created_at_ms: number
}

export interface SessionTreeResponse {
  protocol: string
  root_session_id: string
  selected_session_id: string
  branches: SessionBranch[]
  rewind_effects: string
  budget: string
}

export interface SessionBranchInput {
  source_session_id: string
  source_run_id?: string
  through_message?: number
  session_id?: string
  run_id?: string
  thread_id?: string
  system?: string
  release?: string
  program?: string
  text?: string
  attachments?: unknown[]
  labels?: Record<string, string>
  expected_revision?: string
  idempotency_key?: string
}

export interface SessionMutateInput {
  action: SessionMutateAction
  display_name?: string
  clear_display_name?: boolean
  labels?: Record<string, string>
  source_run_id?: string
  pin_mode?: { mode: 'follow_active' } | { mode: 'pinned'; release: string }
  dry_run?: boolean
  expected_revision?: string
  idempotency_key?: string
}

export type WorkBlocker =
  | { kind: 'approval'; run_id: string; call_id: string }
  | { kind: 'human_input'; run_id: string }
  | { kind: 'budget_exceeded'; run_id: string }
  | { kind: 'reconciliation'; run_id: string; reason: string }

export interface WorkNode {
  work_id: string
  run_id: string
  root_run_id: string
  parent_work_id: string | null
  kind: string
  name: string
  status: string
  native_status: string
  revision: string
  node_id: string | null
  workflow: { id: string; version: string } | null
  blocked_by: WorkBlocker | null
  actions: string[]
  cancellation_pending: boolean
}

export interface WorkPage {
  protocol: string
  root: WorkNode
  items: WorkNode[]
  next_cursor: string | null
  watermark: string
}

export interface SessionWorkPage {
  session_id: string
  items: WorkNode[]
  next_cursor: string | null
  watermark: string
}

export interface RunTarget {
  system: string
  release: string
  program: string
}

export interface RunStatusView {
  format: string
  execution: {
    run_id: string
    status: string
    error: string | null
    error_bytes?: number
    error_truncated?: boolean
    output?: { preview: string; bytes: number; truncated: boolean } | null
    model_failure?: Record<string, unknown> | null
  } | null
  live: unknown
  children_summary?: { by_status?: Record<string, number> }
  run: {
    sequence: number
    status: string
    request: {
      run_id: string
      thread_id: string
      system: string
      release: string
      program: string
    }
  }
  work?: WorkNode
}

export interface RunResultView {
  format: string
  run_id: string
  job_status: string
  status: string | null
  outcome:
    | {
        kind: 'completed'
        status: string
        stop_reason?: string | null
        refusal?: string | null
        output: string
        message_count: number
        has_pending_work: boolean
      }
    | {
        kind: 'paused'
        reason: unknown
        message_count: number
        has_pending_work: boolean
      }
    | {
        kind: 'cancelled' | 'budget_exceeded'
        message_count: number
        has_pending_work: boolean
      }
    | null
  error: string | null
  model_failure: Record<string, unknown> | null
  children_summary?: { by_status?: Record<string, number> }
}

export interface ToolCallDto {
  id: string
  name: string
  arguments: unknown
}

export interface ApprovalScopeOffer {
  policy_id?: string
  match?: unknown
  scopes?: string[]
  memory?: string
}

export interface PendingApprovalItem {
  approval_id: string
  run_id: string
  thread_id: string
  step: number
  call: ToolCallDto
  policy_id: string | null
  can_allow_for_session: boolean
  scope_offer: ApprovalScopeOffer | null
}

export interface HumanGateItem {
  gate_id: string
  root_run_id: string
  target_run_id: string
  node_id: string | null
  response_schema: unknown
  expected_request: unknown
}

export interface ModelRetryItem {
  ticket_id: string
  ticket: Record<string, unknown>
}

export interface RunRecoveryView {
  format: string
  run_id: string
  approvals: PendingApprovalItem[]
  human_gates: HumanGateItem[]
  model_retry: ModelRetryItem | null
  complete?: boolean
  issues?: { target_run_id: string; part: string; code: string; message: string }[]
  reconciliation: {
    root_tool: unknown
    children: unknown[]
    models: unknown[]
    hooks: unknown[]
  }
}

export interface RunInputRequest {
  kind: RunInputKind
  text?: string
  attachments?: unknown[]
  call_id?: string
  tool?: string
  arguments?: unknown
  target_run_id?: string
  thread_id?: string
  agent?: string
  idempotency_key?: string
}

export interface MailDelivery {
  sequence: number
  digest: string
  envelope: {
    address: {
      root_run_id: string
      run_id: string
      thread_id: string
      agent: string
    }
    input_id: string
    input: unknown
  }
  status: 'pending' | 'claimed' | 'delivered' | 'rejected'
  reason?: string | null
}

export interface RunControlInput {
  action: RunControlAction
  work_id?: string
  approval_id?: string
  allow?: boolean
  continue_run?: boolean
  scope?: ApprovalScope
  gate_id?: string
  ticket_id?: string
  value?: unknown
  reconcile_kind?: 'model' | 'hook' | 'root_tool' | 'child'
  receipt?: Record<string, unknown>
  limits?: Record<string, unknown>
  profile_identity?: string
  reason?: string
  acknowledge_unresolved?: boolean
  expected_revision?: string
  idempotency_key?: string
}

export interface EventScope {
  root_run_id: string
  run_id: string
  thread_id: string
  parent_run_id: string | null
  node_id: string | null
  agent: string
}

export type ModelDelta =
  | { kind: 'text'; text: string }
  | { kind: 'reasoning'; text: string }
  | { kind: 'tool_call'; index: number; id?: string | null; name?: string | null; arguments?: string | null }
  | { kind: 'status'; name: string; data: unknown }

export type ToolProgress =
  | { kind: 'text'; text: string }
  | { kind: 'content'; blocks: unknown[] }
  | { kind: 'custom'; subkind: string; payload: unknown }

export type RunEvent =
  | { type: 'run_started'; resume: boolean }
  | {
      type: 'input'
      input_id: string
      sequence: number
      kind: 'interject' | 'follow_up' | 'tool' | 'peer_media'
      status: 'pending' | 'claimed' | 'delivered' | 'rejected'
      reason?: string | null
    }
  | { type: 'model_started'; step: number }
  | { type: 'model_delta'; delta: ModelDelta }
  | { type: 'model_completed'; output: string }
  | { type: 'model_usage'; input_tokens: number; output_tokens: number; info?: Record<string, unknown> }
  | { type: 'tool_started'; call: ToolCallDto }
  | { type: 'tool_resumed'; call: ToolCallDto }
  | { type: 'tool_progress'; call_id: string; progress: ToolProgress }
  | { type: 'tool_completed'; call_id: string; result: unknown; is_error: boolean }
  | { type: 'context_projection'; policy: string; diagnostic: unknown }
  | { type: 'hook'; event_id: string; event_name: string; hook: string; status: string; detail?: string | null }
  | { type: 'workflow'; reference: unknown; operation_id: string; name: string; node_id?: string | null; payload: unknown }
  | { type: 'finished' }
  | { type: 'terminated'; status: RunTerminalStatus; reason?: unknown }

export interface EventEnvelope {
  version: number
  cursor: number | string
  timestamp_ms: number
  scope: EventScope
  event: RunEvent
}

export interface WorkspaceChangeEvent {
  sessions: boolean
  runs: boolean
}

export interface SseFrame {
  event: string
  id: string
  data: string
}

export interface StreamHandle {
  close: () => void
}

const MAX_EXACT_U64 = 9223372036854775807n
const SUPERSEDED_STATUS = 'nofy_model_response_superseded_v1'

export function formatExactCursor(value: number | bigint | string): string {
  const raw = typeof value === 'string' ? value.trim() : value.toString()
  if (!/^(?:0|[1-9][0-9]*)$/.test(raw)) {
    throw new NofydError('无效的十进制游标或版本号', 400, 'invalid')
  }
  const parsed = BigInt(raw)
  if (parsed > MAX_EXACT_U64) {
    throw new NofydError('游标超出协议允许范围', 400, 'invalid')
  }
  return raw
}

export function extractLaunchTicket(hash: string): string | null {
  const trimmed = hash.replace(/^#/, '')
  if (!trimmed) return null
  const params = new URLSearchParams(trimmed)
  const ticket = params.get('ticket')?.trim()
  return ticket ? ticket : null
}

export function readConnectionConfig(): ConnectionConfig {
  if (typeof window === 'undefined') return { ...defaultConnectionConfig }
  try {
    const raw = window.localStorage.getItem(connectionStorageKey)
    const token = window.sessionStorage.getItem(tokenSessionKey) || ''
    if (!raw) return { ...defaultConnectionConfig, token }
    const parsed = JSON.parse(raw) as Partial<ConnectionConfig>
    const mode: ConnectionMode = parsed.mode === 'live' ? 'live' : 'offline'
    const authMode: AuthMode =
      parsed.authMode === 'dev-proxy' || parsed.authMode === 'direct' || parsed.authMode === 'proxy'
        ? parsed.authMode
        : 'proxy'
    const approvalMode =
      parsed.approvalMode === 'ask' || parsed.approvalMode === 'auto' || parsed.approvalMode === 'full_access'
        ? parsed.approvalMode
        : undefined
    return {
      mode,
      authMode,
      endpoint: typeof parsed.endpoint === 'string' && parsed.endpoint.trim()
        ? parsed.endpoint.trim()
        : defaultConnectionConfig.endpoint,
      token,
      system: typeof parsed.system === 'string' && parsed.system.trim() ? parsed.system.trim() : undefined,
      program: typeof parsed.program === 'string' && parsed.program.trim() ? parsed.program.trim() : undefined,
      approvalMode,
    }
  } catch {
    return { ...defaultConnectionConfig }
  }
}

export function saveConnectionConfig(config: ConnectionConfig): void {
  if (typeof window === 'undefined') return
  const persisted = compactObject({
    mode: config.mode,
    authMode: config.authMode,
    endpoint: config.endpoint.trim() || defaultConnectionConfig.endpoint,
    system: config.system?.trim() || undefined,
    program: config.program?.trim() || undefined,
    approvalMode: config.approvalMode,
  })
  window.localStorage.setItem(connectionStorageKey, JSON.stringify(persisted))
  if (config.token.trim()) {
    window.sessionStorage.setItem(tokenSessionKey, config.token.trim())
  } else {
    window.sessionStorage.removeItem(tokenSessionKey)
  }
}

function compactObject<T extends Record<string, unknown>>(obj: T): Record<string, unknown> {
  const out: Record<string, unknown> = {}
  for (const [key, value] of Object.entries(obj)) {
    if (value !== undefined) out[key] = value
  }
  return out
}

export function newOperationKey(): string {
  // getRandomValues is available for local development on non-secure LAN
  // origins too; never use an insecure random fallback for command identity.
  const bytes = globalThis.crypto.getRandomValues(new Uint8Array(16))
  return 'web-' + Array.from(bytes, b => b.toString(16).padStart(2, '0')).join('')
}

function normalizeBaseUrl(config: Pick<ConnectionConfig, 'authMode' | 'endpoint'>): string {
  if (config.authMode !== 'direct') return ''
  return config.endpoint.trim().replace(/\/+$/, '')
}

function buildQuery(params: Record<string, string | number | boolean | undefined>): string {
  const search = new URLSearchParams()
  for (const [key, value] of Object.entries(params)) {
    if (value === undefined || value === '') continue
    search.set(key, String(value))
  }
  const encoded = search.toString()
  return encoded ? `?${encoded}` : ''
}

export async function parseSseStream(
  stream: ReadableStream<Uint8Array>,
  onFrame: (frame: SseFrame) => void,
  signal?: AbortSignal,
): Promise<void> {
  const reader = stream.getReader()
  const decoder = new TextDecoder('utf-8', { fatal: true })
  const maxFrameUnits = 8 * 1024 * 1024
  let dataUnits = 0
  let buffer = ''
  let eventName = 'message'
  let eventId = ''
  let dataLines: string[] = []

  const dispatch = () => {
    if (dataLines.length === 0) {
      eventName = 'message'
      return
    }
    onFrame({
      event: eventName || 'message',
      id: eventId,
      data: dataLines.join('\n'),
    })
    eventName = 'message'
    dataLines = []
    dataUnits = 0
  }

  const processLine = (rawLine: string) => {
    const line = rawLine.endsWith('\r') ? rawLine.slice(0, -1) : rawLine
    if (line === '') {
      dispatch()
      return
    }
    if (line.startsWith(':')) return
    const colon = line.indexOf(':')
    const field = colon === -1 ? line : line.slice(0, colon)
    let value = colon === -1 ? '' : line.slice(colon + 1)
    if (value.startsWith(' ')) value = value.slice(1)
    if (field === 'event') eventName = value
    else if (field === 'data') {
      dataUnits += value.length + 1
      if (dataUnits > maxFrameUnits) throw new NofydError('事件流单帧超出传输边界', 0, 'unsupported_protocol')
      dataLines.push(value)
    }
    else if (field === 'id' && !value.includes('\0')) eventId = value
  }

  const onAbort = () => {
    void reader.cancel().catch(() => {})
  }
  signal?.addEventListener('abort', onAbort, { once: true })

  try {
    while (true) {
      if (signal?.aborted) break
      const { done, value } = await reader.read()
      if (done) break
      buffer += decoder.decode(value, { stream: true })
      let newlineIndex = buffer.indexOf('\n')
      while (newlineIndex !== -1) {
        const line = buffer.slice(0, newlineIndex)
        buffer = buffer.slice(newlineIndex + 1)
        processLine(line)
        newlineIndex = buffer.indexOf('\n')
      }
      if (buffer.length > maxFrameUnits) throw new NofydError('事件流单行超出传输边界', 0, 'unsupported_protocol')
    }
    if (!signal?.aborted) {
      buffer += decoder.decode()
      if (buffer.length > 0 || dataLines.length > 0 || eventName !== 'message') {
        throw new NofydError('事件流在帧未完成时断开', 0, 'stream_disconnected')
      }
    }
  } catch (error) {
    // Abandon this unread response before reconnecting from the last
    // acknowledged cursor. Never consume later frames after a broken frame.
    await reader.cancel().catch(() => {})
    throw error
  } finally {
    signal?.removeEventListener('abort', onAbort)
    reader.releaseLock()
  }
}

function parseStreamJson(data: string): unknown {
  try {
    return JSON.parse(data)
  } catch {
    throw new NofydError('事件流 JSON 无效，保留最后已确认游标重连', 0, 'unsupported_protocol')
  }
}

function reconnectWait(delay: number, signal: AbortSignal): Promise<void> {
  return new Promise(resolve => {
    if (signal.aborted) { resolve(); return }
    const finish = () => {
      clearTimeout(timer)
      signal.removeEventListener('abort', finish)
      resolve()
    }
    const timer = setTimeout(finish, delay)
    signal.addEventListener('abort', finish, { once: true })
  })
}

export interface NofydClientOptions {
  authMode: AuthMode
  endpoint?: string
  token?: string
  csrfToken?: string
  fetchImpl?: typeof fetch
}

export class NofydClient {
  private readonly authMode: AuthMode
  private readonly baseUrl: string
  private readonly token: string
  private csrfToken: string
  private readonly fetchImpl: typeof fetch
  // Logical write identity survives transport uncertainty in this client.
  private readonly pendingWrites = new Map<string, string>()

  constructor(options: NofydClientOptions) {
    this.authMode = options.authMode
    this.baseUrl = normalizeBaseUrl({
      authMode: options.authMode,
      endpoint: options.endpoint || defaultConnectionConfig.endpoint,
    })
    this.token = options.token?.trim() || ''
    this.csrfToken = options.csrfToken?.trim() || ''
    this.fetchImpl = options.fetchImpl || globalThis.fetch.bind(globalThis)
  }

  getCsrfToken(): string {
    return this.csrfToken
  }

  setCsrfToken(token: string): void {
    this.csrfToken = token.trim()
  }

  private headers(method: string, extra?: Record<string, string>): Record<string, string> {
    const out: Record<string, string> = {
      Accept: 'application/json',
      ...extra,
    }
    if (this.authMode === 'dev-proxy') {
      if (method !== 'GET' && method !== 'HEAD' && this.csrfToken) {
        out['x-nofy-csrf'] = this.csrfToken
      }
    } else if (this.token) {
      out.Authorization = `Bearer ${this.token}`
    }
    return out
  }

  private credentials(): RequestCredentials | undefined {
    return this.authMode === 'dev-proxy' ? 'same-origin' : undefined
  }

  private async request<T>(
    method: 'GET' | 'POST',
    path: string,
    body?: Record<string, unknown>,
    signal?: AbortSignal,
  ): Promise<T> {
    const write = method === 'POST' && path.startsWith('/api/v1/') && body?.dry_run !== true
    const signature = write ? path + JSON.stringify(body || {}) : ''
    if (write && body && !body.idempotency_key) {
      const key = this.pendingWrites.get(signature) || newOperationKey()
      body = { ...body, idempotency_key: key }
      this.pendingWrites.set(signature, key)
    }
    const refs = (write && body) ? {
      idempotency_key: body.idempotency_key,
      session_id: body.session_id,
      run_id: body.run_id,
      path,
    } : undefined
    const unknown = (status: number, reason: string) => new NofydError(
      '服务端尚未确认操作结果，请按原始请求身份核实，不要另发新请求。',
      status, 'result_unconfirmed', { reason, refs, delivery: 'unconfirmed' },
    )
    const url = `${this.baseUrl}${path}`
    const headers = this.headers(method, body ? { 'Content-Type': 'application/json' } : undefined)
    let response: Response
    try {
      response = await this.fetchImpl(url, {
        method,
        headers,
        credentials: this.credentials(),
        body: body ? JSON.stringify(body) : undefined,
        signal,
      })
    } catch (error) {
      if (write) throw unknown(0, signal?.aborted ? 'aborted_after_dispatch' : 'transport')
      if (signal?.aborted) {
        throw new NofydError('请求已取消', 0, 'aborted')
      }
      const hint =
        this.authMode === 'direct'
          ? '无法连接 nofyd（若在浏览器中跨域直连 127.0.0.1:7331，nofyd 默认不输出 CORS 头，请改用同源 Vite 代理或 nofyd dev-proxy）'
          : '无法连接 nofyd 服务，请确认服务已启动且代理配置正确'
      throw new NofydError(
        error instanceof Error && error.message ? `${hint}：${error.message}` : hint,
        0,
        'network_or_cors',
      )
    }

    if (response.status === 204) {
      if (write) throw unknown(response.status, 'missing_write_receipt')
      return undefined as T
    }

    let text: string
    try {
      text = await response.text()
    } catch {
      if (write) throw unknown(response.status, 'response_interrupted')
      throw new NofydError('nofyd 响应读取中断', response.status, 'unavailable')
    }
    let parsed: unknown = undefined
    if (text) {
      try {
        parsed = JSON.parse(text)
      } catch {
        parsed = undefined
      }
    }

    if (!response.ok) {
      const envelope = parsed as ErrorEnvelopePayload | undefined
      const code = envelope?.error?.code || `http_${response.status}`
      const message =
        envelope?.error?.message ||
        (response.status === 401
          ? '未认证：请检查访问令牌或 dev-proxy 会话'
          : response.status === 403
            ? '权限不足或 CSRF 校验未通过'
            : response.status === 503
              ? 'nofyd 暂时不可用或结果尚未确认'
              : `请求失败 (${response.status})`)
      const knownServerRejection =
        ((code === 'busy' || code === 'unavailable') && response.status === 503) ||
        (code === 'storage_fault' && response.status === 500)
      if (write && response.status >= 500 && code !== 'result_unconfirmed' &&
          !(knownServerRejection && typeof envelope?.error?.message === 'string')) {
        throw unknown(response.status, 'unclassified_server_response')
      }
      if (write && code === 'result_unconfirmed') {
        throw new NofydError(message, response.status, code, { ...envelope?.error?.details, refs, delivery: 'unconfirmed' })
      }
      if (write && code !== 'busy' && code !== 'unavailable') this.pendingWrites.delete(signature)
      throw new NofydError(message, response.status, code, { ...envelope?.error?.details, refs })
    }

    if (write) {
      if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
        throw unknown(response.status, 'invalid_receipt_shape')
      }
      const value = parsed as Record<string, unknown>
      const key = body?.idempotency_key
      if (path.includes('/sessions/')) {
        if (typeof value.session_id !== 'string' || typeof value.command_id !== 'string' ||
            typeof value.phase !== 'string' || value.command_id !== key ||
            (typeof body?.session_id === 'string' && value.session_id !== body.session_id)) {
          throw unknown(response.status, 'receipt_identity_or_shape')
        }
        if (value.phase === 'rejected') {
          const error = value.error as SessionReceipt['error']
          const nativeCode = typeof error === 'object' && error?.code ? error.code : 'policy_rejected'
          const message = typeof error === 'string' ? error : error?.message || '会话操作被拒绝'
          if (nativeCode === 'policy_evaluation_unconfirmed' || nativeCode === 'result_unconfirmed') {
            // The admission was not granted, but evaluator effects are unknown.
            // Retain the original pending key instead of authorizing a new ID.
            throw new NofydError(message, response.status, 'result_unconfirmed',
              { receipt: value, refs, native_code: nativeCode, delivery: 'unconfirmed' })
          }
          this.pendingWrites.delete(signature)
          throw new NofydError(message, response.status, nativeCode, { receipt: value, refs })
        }
        if (!['accepted', 'prepared', 'applied', 'completed'].includes(value.phase)) {
          throw unknown(response.status, 'unknown_receipt_phase')
        }
      } else if (path.endsWith('/inputs')) {
        const delivery = value as unknown as MailDelivery
        if (delivery.envelope?.input_id !== key || !['pending', 'claimed', 'delivered', 'rejected'].includes(delivery.status)) {
          throw unknown(response.status, 'receipt_identity_or_shape')
        }
        if (delivery.status === 'rejected') {
          this.pendingWrites.delete(signature)
          throw new NofydError(delivery.reason || '输入未被接纳', response.status, 'policy_rejected', { receipt: value, refs })
        }
      } else if (path.endsWith('/control')) {
        // Control actions acknowledge a command, not its asynchronously
        // executed result. Accept the root action receipt or nested work receipt.
        const record = value.record as Record<string, unknown> | undefined
        const receipt = value.receipt as Record<string, unknown> | undefined
        const action = record?.action as Record<string, unknown> | undefined
        const returned = value.command_id ?? receipt?.command_id ?? action?.command_id
        const approved = body?.action === 'approve' && value.action === 'approve' &&
          value.approval_id === body.approval_id && value.allow === body.allow &&
          value.scope === body.scope && value.continue_run === body.continue_run
        const workControl = typeof value.work_id === 'string' && typeof value.phase === 'string'
        if (!approved && (returned !== key || (!workControl && value.action !== body?.action))) {
          throw unknown(response.status, 'receipt_identity_or_shape')
        }
      }
      this.pendingWrites.delete(signature)
    }
    return parsed as T
  }

  // ---- Dev-proxy BFF auth routes ----

  async bootstrapDevProxy(ticket: string): Promise<{ csrfToken: string }> {
    const result = await this.request<{ csrfToken: string }>('POST', '/local/bootstrap', { ticket })
    this.csrfToken = result.csrfToken
    return result
  }

  async resumeDevProxySession(): Promise<{ csrfToken: string }> {
    const result = await this.request<{ csrfToken: string }>('GET', '/local/session')
    this.csrfToken = result.csrfToken
    return result
  }

  async logoutDevProxy(): Promise<void> {
    await this.request<void>('POST', '/local/logout')
    this.csrfToken = ''
  }

  // ---- Protocol & Sessions ----

  async probe(signal?: AbortSignal): Promise<ProtocolDiscovery> {
    return this.request<ProtocolDiscovery>('GET', '/api/v1/protocol', undefined, signal)
  }

  async listSessions(options?: {
    after?: string
    limit?: number
    includeArchived?: boolean
  }, signal?: AbortSignal): Promise<SessionListResponse> {
    const query = buildQuery({
      after: options?.after,
      limit: options?.limit,
      include_archived: options?.includeArchived,
    })
    return this.request<SessionListResponse>('GET', `/api/v1/sessions${query}`, undefined, signal)
  }

  async sendSession(input: SessionSendInput, signal?: AbortSignal): Promise<SessionReceipt> {
    const payload = compactObject({
      session_id: input.session_id,
      text: input.text,
      attachments: input.attachments,
      parameters: input.parameters,
      system: input.system,
      release: input.release,
      program: input.program,
      run_id: input.run_id,
      thread_id: input.thread_id,
      labels: input.labels,
      approval_mode: input.approval_mode,
      expected_revision: input.expected_revision ? formatExactCursor(input.expected_revision) : undefined,
      idempotency_key: input.idempotency_key,
    })
    return this.request<SessionReceipt>('POST', '/api/v1/sessions/send', payload, signal)
  }

  async inspectSessionCommand(sessionId: string, commandId: string): Promise<SessionReceipt> {
    const receipt = await this.request<SessionReceipt>('GET', '/api/v1/sessions/' + encodeURIComponent(sessionId) +
      buildQuery({ view: 'command', command_id: commandId }))
    const error = receipt?.error
    const nativeCode = typeof error === 'object' && error?.code
    if (receipt?.phase === 'rejected' && (nativeCode === 'policy_evaluation_unconfirmed' || nativeCode === 'result_unconfirmed')) {
      throw new NofydError(typeof error === 'object' && error?.message || '会话策略执行结果待确认', 200, 'result_unconfirmed',
        { receipt, refs: { session_id: sessionId, idempotency_key: commandId }, native_code: nativeCode, delivery: 'unconfirmed' })
    }
    return receipt
  }

  async inspectInputReceipt(runId: string, inputId: string): Promise<MailDelivery> {
    return this.request<MailDelivery>('GET', '/api/v1/runs/' + encodeURIComponent(runId) +
      buildQuery({ input_id: inputId }))
  }

  async inspectSessionSummary(sessionId: string, signal?: AbortSignal): Promise<SessionState> {
    return this.request<SessionState>(
      'GET',
      `/api/v1/sessions/${encodeURIComponent(sessionId)}?view=summary`,
      undefined,
      signal,
    )
  }

  async inspectSessionTurns(
    sessionId: string,
    options?: { after?: string; limit?: number },
    signal?: AbortSignal,
  ): Promise<SessionTurnsResponse> {
    const query = buildQuery({
      view: 'turns',
      after: options?.after ? formatExactCursor(options.after) : undefined,
      limit: options?.limit,
    })
    return this.request<SessionTurnsResponse>(
      'GET',
      `/api/v1/sessions/${encodeURIComponent(sessionId)}${query}`,
      undefined,
      signal,
    )
  }

  async inspectSessionTree(sessionId: string, signal?: AbortSignal): Promise<SessionTreeResponse> {
    return this.request<SessionTreeResponse>(
      'GET',
      `/api/v1/sessions/${encodeURIComponent(sessionId)}?view=tree`,
      undefined,
      signal,
    )
  }

  async branchSession(input: SessionBranchInput, signal?: AbortSignal): Promise<SessionReceipt> {
    const payload = compactObject({
      source_session_id: input.source_session_id,
      source_run_id: input.source_run_id,
      through_message: input.through_message,
      session_id: input.session_id,
      run_id: input.run_id,
      thread_id: input.thread_id,
      system: input.system,
      release: input.release,
      program: input.program,
      text: input.text,
      attachments: input.attachments,
      labels: input.labels,
      expected_revision: input.expected_revision ? formatExactCursor(input.expected_revision) : undefined,
      idempotency_key: input.idempotency_key,
    })
    return this.request<SessionReceipt>('POST', '/api/v1/sessions/branch', payload, signal)
  }

  async mutateSession(
    sessionId: string,
    input: SessionMutateInput,
    signal?: AbortSignal,
  ): Promise<SessionReceipt> {
    const payload = compactObject({
      action: input.action,
      display_name: input.display_name,
      clear_display_name: input.clear_display_name,
      labels: input.labels,
      source_run_id: input.source_run_id,
      pin_mode: input.pin_mode,
      dry_run: input.dry_run,
      expected_revision: input.expected_revision ? formatExactCursor(input.expected_revision) : undefined,
      idempotency_key: input.idempotency_key,
    })
    return this.request<SessionReceipt>(
      'POST',
      `/api/v1/sessions/${encodeURIComponent(sessionId)}/mutate`,
      payload,
      signal,
    )
  }

  // ---- Runs, Work Tree (Stage F Async Commands), Inputs & Controls ----

  async listTargets(sessionId?: string, signal?: AbortSignal): Promise<{ targets: RunTarget[] }> {
    const query = buildQuery({ targets: true, session_id: sessionId })
    return this.request<{ targets: RunTarget[] }>('GET', `/api/v1/runs${query}`, undefined, signal)
  }

  async listSessionWork(
    sessionId: string,
    options?: { after?: string; limit?: number },
    signal?: AbortSignal,
  ): Promise<SessionWorkPage> {
    const query = buildQuery({
      session_id: sessionId,
      after: options?.after,
      limit: options?.limit,
    })
    return this.request<SessionWorkPage>('GET', `/api/v1/runs${query}`, undefined, signal)
  }

  async listRunWork(
    runId: string,
    options?: { after?: string; limit?: number },
    signal?: AbortSignal,
  ): Promise<WorkPage> {
    const query = buildQuery({
      run_id: runId,
      after: options?.after,
      limit: options?.limit,
    })
    return this.request<WorkPage>('GET', `/api/v1/runs${query}`, undefined, signal)
  }

  async inspectRunStatus(runId: string, signal?: AbortSignal): Promise<RunStatusView> {
    return this.request<RunStatusView>(
      'GET',
      `/api/v1/runs/${encodeURIComponent(runId)}?view=status`,
      undefined,
      signal,
    )
  }

  async inspectRunResult(runId: string, signal?: AbortSignal): Promise<RunResultView> {
    return this.request<RunResultView>(
      'GET',
      `/api/v1/runs/${encodeURIComponent(runId)}?view=result`,
      undefined,
      signal,
    )
  }

  async inspectRunRecovery(runId: string, signal?: AbortSignal): Promise<RunRecoveryView> {
    return this.request<RunRecoveryView>(
      'GET',
      `/api/v1/runs/${encodeURIComponent(runId)}?view=recovery`,
      undefined,
      signal,
    )
  }

  async waitRun(
    runId: string,
    options?: {
      sessionId?: string
      mode?: 'settled' | 'events' | 'changes'
      after?: string
      limit?: number
      timeoutMs?: number
      workIds?: string[]
    },
    signal?: AbortSignal,
  ): Promise<Record<string, unknown>> {
    const query = buildQuery({
      session_id: options?.sessionId,
      mode: options?.mode,
      after:
        options?.after === undefined || options.after === ''
          ? undefined
          : options.mode === 'changes'
            ? options.after
            : formatExactCursor(options.after),
      limit: options?.limit,
      timeout_ms: options?.timeoutMs,
      work_ids: options?.workIds?.length ? options.workIds.join(',') : undefined,
    })
    return this.request<Record<string, unknown>>(
      'GET',
      `/api/v1/runs/${encodeURIComponent(runId)}/wait${query}`,
      undefined,
      signal,
    )
  }

  async sendRunInput(
    runId: string,
    input: RunInputRequest,
    signal?: AbortSignal,
  ): Promise<MailDelivery> {
    const payload = compactObject({
      kind: input.kind,
      text: input.text,
      attachments: input.attachments,
      call_id: input.call_id,
      tool: input.tool,
      arguments: input.arguments,
      target_run_id: input.target_run_id,
      thread_id: input.thread_id,
      agent: input.agent,
      idempotency_key: input.idempotency_key,
    })
    return this.request<MailDelivery>(
      'POST',
      `/api/v1/runs/${encodeURIComponent(runId)}/inputs`,
      payload,
      signal,
    )
  }

  async controlRun(
    runId: string,
    input: RunControlInput,
    signal?: AbortSignal,
  ): Promise<Record<string, unknown>> {
    const payload = compactObject({
      action: input.action,
      work_id: input.work_id,
      approval_id: input.approval_id,
      allow: input.allow,
      continue_run: input.continue_run,
      scope: input.scope,
      gate_id: input.gate_id,
      ticket_id: input.ticket_id,
      value: input.value,
      reconcile_kind: input.reconcile_kind,
      receipt: input.receipt,
      limits: input.limits,
      profile_identity: input.profile_identity,
      reason: input.reason,
      acknowledge_unresolved: input.acknowledge_unresolved,
      expected_revision: input.expected_revision ? formatExactCursor(input.expected_revision) : undefined,
      idempotency_key: input.idempotency_key,
    })
    return this.request<Record<string, unknown>>(
      'POST',
      `/api/v1/runs/${encodeURIComponent(runId)}/control`,
      payload,
      signal,
    )
  }

  async approveTool(
    runId: string,
    approvalId: string,
    allow: boolean,
    options?: { scope?: ApprovalScope; continueRun?: boolean },
    signal?: AbortSignal,
  ): Promise<Record<string, unknown>> {
    return this.controlRun(
      runId,
      {
        action: 'approve',
        approval_id: approvalId,
        allow,
        scope: options?.scope ?? 'once',
        continue_run: options?.continueRun ?? true,
      },
      signal,
    )
  }

  async cancelRun(
    runId: string,
    options?: { workId?: string; expectedRevision?: string; idempotencyKey?: string },
    signal?: AbortSignal,
  ): Promise<Record<string, unknown>> {
    return this.controlRun(
      runId,
      {
        action: 'cancel',
        work_id: options?.workId,
        expected_revision: options?.expectedRevision,
        idempotency_key: options?.idempotencyKey,
      },
      signal,
    )
  }

  async answerHumanGate(
    runId: string,
    gateId: string,
    value: unknown,
    idempotencyKey?: string,
    signal?: AbortSignal,
  ): Promise<Record<string, unknown>> {
    return this.controlRun(
      runId,
      {
        action: 'human',
        gate_id: gateId,
        value,
        idempotency_key: idempotencyKey,
      },
      signal,
    )
  }

  async retryModel(
    runId: string,
    ticketId: string,
    idempotencyKey?: string,
    signal?: AbortSignal,
  ): Promise<Record<string, unknown>> {
    return this.controlRun(
      runId,
      {
        action: 'retry_model',
        ticket_id: ticketId,
        idempotency_key: idempotencyKey,
      },
      signal,
    )
  }

  // ---- Fetch-based SSE Streams (supports Bearer + Last-Event-ID + dev-proxy cookie) ----

  streamRunEvents(
    runId: string,
    options: {
      after?: string
      limit?: number
      reconnect?: boolean
      reconnectDelayMs?: number
      onEvent: (envelope: EventEnvelope) => void
      onError?: (error: NofydError) => void
      onStatus?: (status: 'connecting' | 'open' | 'reconnecting' | 'closed') => void
    },
  ): StreamHandle {
    const controller = new AbortController()
    let lastCursor = options.after ? BigInt(formatExactCursor(options.after)) : 0n
    const limit = options.limit ?? 100
    const reconnect = options.reconnect ?? true
    const baseDelay = options.reconnectDelayMs ?? 1200

    const loop = async () => {
      let attempt = 0
      while (!controller.signal.aborted) {
        options.onStatus?.(attempt === 0 ? 'connecting' : 'reconnecting')
        const query = buildQuery({
          after: lastCursor.toString(),
          limit,
        })
        const headers = this.headers('GET', {
          Accept: 'text/event-stream',
          ...(lastCursor > 0n ? { 'Last-Event-ID': lastCursor.toString() } : {}),
        })

        let fatal = false
        try {
          const response = await this.fetchImpl(
            `${this.baseUrl}/api/v1/runs/${encodeURIComponent(runId)}/stream${query}`,
            {
              method: 'GET',
              headers,
              credentials: this.credentials(),
              signal: controller.signal,
            },
          )
          if (!response.ok || !response.body) {
            const text = await response.text().catch(() => '')
            let parsed: ErrorEnvelopePayload | undefined
            try {
              parsed = text ? (JSON.parse(text) as ErrorEnvelopePayload) : undefined
            } catch {
              parsed = undefined
            }
            const err = new NofydError(
              parsed?.error?.message || `事件流连接失败 (${response.status})`,
              response.status,
              parsed?.error?.code || `http_${response.status}`,
              parsed?.error?.details,
            )
            options.onError?.(err)
            if (response.status === 401 || response.status === 403 || response.status === 404) {
              fatal = true
            }
          } else {
            options.onStatus?.('open')
            await parseSseStream(
              response.body,
              frame => {
                if (frame.event === 'error') {
                  const payload = parseStreamJson(frame.data) as ErrorEnvelopePayload & { message?: string }
                  throw new NofydError(payload.error?.message || payload.message || '事件流出错', 0,
                    payload.error?.code || 'stream_error', { ...payload.error?.details, last_cursor: lastCursor.toString() })
                }
                if (frame.event !== 'runtime') return
                const envelope = parseStreamJson(frame.data) as EventEnvelope
                if (!envelope || envelope.version !== 1 || !envelope.scope || !envelope.event ||
                    typeof envelope.event.type !== 'string' || typeof envelope.scope.root_run_id !== 'string') {
                  throw new NofydError('事件流回执结构无效', 0, 'unsupported_protocol', { last_cursor: lastCursor.toString() })
                }
                const cursorRaw = frame.id || String(envelope.cursor)
                const cursor = BigInt(formatExactCursor(cursorRaw))
                if (typeof envelope.cursor === 'string' || Number.isSafeInteger(envelope.cursor)) {
                  if (formatExactCursor(envelope.cursor) !== cursorRaw) {
                    throw new NofydError('事件流游标身份不一致', 0, 'unsupported_protocol', { last_cursor: lastCursor.toString() })
                  }
                }
                if (cursor <= lastCursor) return
                options.onEvent({ ...envelope, cursor: cursorRaw })
                lastCursor = cursor
                attempt = 0
              },
              controller.signal,
            )
          }
        } catch (error) {
          if (controller.signal.aborted) break
          options.onError?.(
            error instanceof NofydError
              ? error
              : new NofydError(error instanceof Error ? error.message : '事件流中断', 0, 'stream_disconnected'),
          )
        }

        if (!reconnect || fatal || controller.signal.aborted) break
        attempt += 1
        const delay = Math.min(10000, baseDelay * Math.min(6, attempt))
        await reconnectWait(delay, controller.signal)
      }
      options.onStatus?.('closed')
    }

    void loop()
    return {
      close: () => controller.abort(),
    }
  }

  streamWorkspaceChanges(options: {
    reconnect?: boolean
    reconnectDelayMs?: number
    onChange: (change: WorkspaceChangeEvent) => void
    onError?: (error: NofydError) => void
    onStatus?: (status: 'connecting' | 'open' | 'reconnecting' | 'closed') => void
  }): StreamHandle {
    const controller = new AbortController()
    const reconnect = options.reconnect ?? true
    const baseDelay = options.reconnectDelayMs ?? 1500

    const loop = async () => {
      let attempt = 0
      while (!controller.signal.aborted) {
        options.onStatus?.(attempt === 0 ? 'connecting' : 'reconnecting')
        const headers = this.headers('GET', { Accept: 'text/event-stream' })
        let fatal = false
        try {
          const response = await this.fetchImpl(`${this.baseUrl}/api/v1/workspace/changes`, {
            method: 'GET',
            headers,
            credentials: this.credentials(),
            signal: controller.signal,
          })
          if (!response.ok || !response.body) {
            const payload = await response.json().catch(() => null) as ErrorEnvelopePayload | null
            const err = new NofydError(payload?.error?.message || '工作区变更流失败 (' + response.status + ')',
              response.status, payload?.error?.code || 'http_' + response.status, payload?.error?.details)
            options.onError?.(err)
            if (response.status === 401 || response.status === 403) fatal = true
          } else {
            options.onStatus?.('open')
            await parseSseStream(
              response.body,
              frame => {
                if (frame.event === 'error') {
                  const data = parseStreamJson(frame.data) as ErrorEnvelopePayload & { message?: string }
                  throw new NofydError(data.error?.message || data.message || '工作区事件流出错', 0, data.error?.code || 'stream_error', data.error?.details)
                }
                if (frame.event !== 'workspace') return
                const data = parseStreamJson(frame.data) as Partial<WorkspaceChangeEvent>
                if (!data || typeof data.sessions !== 'boolean' || typeof data.runs !== 'boolean') {
                  throw new NofydError('工作区事件流回执结构无效', 0, 'unsupported_protocol')
                }
                options.onChange({ sessions: data.sessions, runs: data.runs })
                attempt = 0
              },
              controller.signal,
            )
          }
        } catch (error) {
          if (controller.signal.aborted) break
          options.onError?.(
            error instanceof NofydError
              ? error
              : new NofydError(error instanceof Error ? error.message : '工作区流断开', 0, 'stream_disconnected'),
          )
        }
        if (!reconnect || fatal || controller.signal.aborted) break
        attempt += 1
        const delay = Math.min(12000, baseDelay * Math.min(6, attempt))
        await reconnectWait(delay, controller.signal)
      }
      options.onStatus?.('closed')
    }

    void loop()
    return {
      close: () => controller.abort(),
    }
  }
}

// ---------------------------------------------------------------------------
// Pure Projections: SSE Run Reducer, Approval Scope Mapping & Attention Groups
// ---------------------------------------------------------------------------

export interface ToolActivityItem {
  callId: string
  name: string
  arguments: unknown
  status: 'streaming' | 'running' | 'completed' | 'error'
  progress: string[]
  result?: unknown
  isError?: boolean
  runId: string
  startedAtMs: number
  completedAtMs?: number
}

export interface InflightInputItem {
  inputId: string
  sequence: number
  kind: 'interject' | 'follow_up' | 'tool' | 'peer_media'
  status: 'pending' | 'claimed' | 'delivered' | 'rejected'
  reason?: string | null
  timestampMs: number
}

export interface LiveRunProjection {
  runId: string
  lastCursor: bigint
  phase: 'idle' | 'running' | 'paused' | 'completed' | 'cancelled' | 'failed' | 'budget_exceeded'
  step: number
  text: string
  committedText: string
  stepText: string
  reasoning: string
  committedReasoning: string
  stepReasoning: string
  tools: ToolActivityItem[]
  inputs: InflightInputItem[]
  usage: { inputTokens: number; outputTokens: number; stopReason?: string } | null
  terminalStatus: RunTerminalStatus | null
  terminalReason: unknown
  eventsCount: number
}

export function createEmptyRunProjection(runId: string): LiveRunProjection {
  return {
    runId,
    lastCursor: 0n,
    phase: 'idle',
    step: 0,
    text: '',
    committedText: '',
    stepText: '',
    reasoning: '',
    committedReasoning: '',
    stepReasoning: '',
    tools: [],
    inputs: [],
    usage: null,
    terminalStatus: null,
    terminalReason: null,
    eventsCount: 0,
  }
}

function joinBlocks(committed: string, current: string): string {
  if (!committed) return current
  if (!current) return committed
  return `${committed}\n\n${current}`
}

function formatToolProgress(progress: ToolProgress): string {
  if (progress.kind === 'text') return progress.text
  if (progress.kind === 'content') return `已返回 ${progress.blocks.length} 段内容`
  return `${progress.subkind}: ${typeof progress.payload === 'string' ? progress.payload : JSON.stringify(progress.payload)}`
}

export function reduceRunEvent(state: LiveRunProjection, envelope: EventEnvelope): LiveRunProjection {
  const cursor = BigInt(formatExactCursor(envelope.cursor))
  if (cursor <= state.lastCursor) return state

  const next: LiveRunProjection = {
    ...state,
    lastCursor: cursor,
    eventsCount: state.eventsCount + 1,
    tools: state.tools,
    inputs: state.inputs,
  }
  const ev = envelope.event
  const isRoot = envelope.scope.run_id === envelope.scope.root_run_id

  switch (ev.type) {
    case 'run_started':
      next.phase = 'running'
      next.terminalStatus = null
      next.terminalReason = null
      return next

    case 'model_started':
      next.phase = 'running'
      if (isRoot) {
        next.step = ev.step
        next.stepText = ''
        next.stepReasoning = ''
        next.text = next.committedText
        next.reasoning = next.committedReasoning
      }
      return next

    case 'model_delta':
      next.phase = 'running'
      if (!isRoot) return next
      if (ev.delta.kind === 'text') {
        next.stepText = state.stepText + ev.delta.text
        next.text = joinBlocks(state.committedText, next.stepText)
      } else if (ev.delta.kind === 'reasoning') {
        next.stepReasoning = state.stepReasoning + ev.delta.text
        next.reasoning = joinBlocks(state.committedReasoning, next.stepReasoning)
      } else if (ev.delta.kind === 'status' && ev.delta.name === SUPERSEDED_STATUS) {
        // An in-flight steer superseded the uncommitted draft from this step.
        next.stepText = ''
        next.stepReasoning = ''
        next.text = state.committedText
        next.reasoning = state.committedReasoning
      }
      return next

    case 'model_completed':
      if (!isRoot) return next
      {
        const finalStepText = ev.output || state.stepText
        next.committedText = joinBlocks(state.committedText, finalStepText)
        next.stepText = ''
        next.text = next.committedText
        if (state.stepReasoning) {
          next.committedReasoning = joinBlocks(state.committedReasoning, state.stepReasoning)
          next.stepReasoning = ''
          next.reasoning = next.committedReasoning
        }
      }
      return next

    case 'model_usage':
      if (!isRoot) return next
      next.usage = {
        inputTokens: (state.usage?.inputTokens ?? 0) + ev.input_tokens,
        outputTokens: (state.usage?.outputTokens ?? 0) + ev.output_tokens,
        stopReason: typeof ev.info?.stop_reason === 'string' ? ev.info.stop_reason : state.usage?.stopReason,
      }
      return next

    case 'tool_started':
    case 'tool_resumed': {
      next.phase = 'running'
      const existing = state.tools.findIndex(item => item.callId === ev.call.id)
      const entry: ToolActivityItem = {
        callId: ev.call.id,
        name: ev.call.name,
        arguments: ev.call.arguments,
        status: 'running',
        progress: existing >= 0 ? state.tools[existing].progress : [],
        runId: envelope.scope.run_id,
        startedAtMs: existing >= 0 ? state.tools[existing].startedAtMs : envelope.timestamp_ms,
      }
      next.tools =
        existing >= 0
          ? state.tools.map((item, idx) => (idx === existing ? entry : item))
          : [...state.tools, entry]
      return next
    }

    case 'tool_progress': {
      const line = formatToolProgress(ev.progress)
      const existing = state.tools.findIndex(item => item.callId === ev.call_id)
      if (existing < 0) return next
      next.tools = state.tools.map((item, idx) =>
        idx === existing ? { ...item, progress: [...item.progress.slice(-19), line] } : item,
      )
      return next
    }

    case 'tool_completed': {
      const existing = state.tools.findIndex(item => item.callId === ev.call_id)
      if (existing < 0) {
        next.tools = [
          ...state.tools,
          {
            callId: ev.call_id,
            name: 'tool',
            arguments: null,
            status: ev.is_error ? 'error' : 'completed',
            progress: [],
            result: ev.result,
            isError: ev.is_error,
            runId: envelope.scope.run_id,
            startedAtMs: envelope.timestamp_ms,
            completedAtMs: envelope.timestamp_ms,
          },
        ]
        return next
      }
      next.tools = state.tools.map((item, idx) =>
        idx === existing
          ? {
              ...item,
              status: ev.is_error ? 'error' : 'completed',
              result: ev.result,
              isError: ev.is_error,
              completedAtMs: envelope.timestamp_ms,
            }
          : item,
      )
      return next
    }

    case 'input': {
      const entry: InflightInputItem = {
        inputId: ev.input_id,
        sequence: ev.sequence,
        kind: ev.kind,
        status: ev.status,
        reason: ev.reason,
        timestampMs: envelope.timestamp_ms,
      }
      const existing = state.inputs.findIndex(item => item.inputId === ev.input_id)
      next.inputs =
        existing >= 0
          ? state.inputs.map((item, idx) => (idx === existing ? entry : item))
          : [...state.inputs, entry]
      return next
    }

    case 'finished':
      if (isRoot && state.phase === 'running') next.phase = 'completed'
      return next

    case 'terminated':
      if (!isRoot) return next
      next.terminalStatus = ev.status
      next.terminalReason = ev.reason ?? null
      if (ev.status === 'paused') next.phase = 'paused'
      else if (ev.status === 'cancelled') next.phase = 'cancelled'
      else if (ev.status === 'budget_exceeded') next.phase = 'budget_exceeded'
      else if (ev.status === 'failed' || ev.status === 'refused' || ev.status === 'truncated') next.phase = 'failed'
      else next.phase = 'completed'
      return next

    default:
      return next
  }
}

/**
 * Resolve exact wire-legal `ApprovalScope` options offered by `nofyd`.
 * Note: runtime `scope_offer.scopes` uses `"thread"` for the thread/workspace anchor,
 * while `POST /api/v1/runs/{id}/control` accepts `ApprovalScopeDto::Workspace` (`"workspace"`).
 */
export function offeredApprovalScopes(approval: PendingApprovalItem): ApprovalScope[] {
  const scopes: ApprovalScope[] = ['once']
  const add = (scope: ApprovalScope) => {
    if (!scopes.includes(scope)) scopes.push(scope)
  }
  const raw = approval.scope_offer?.scopes
  if (Array.isArray(raw) && raw.length > 0) {
    for (const item of raw) {
      if (item === 'once') add('once')
      else if (item === 'root') add('root')
      else if (item === 'session') add('session')
      else if (item === 'thread' || item === 'workspace') add('workspace')
    }
  } else if (approval.can_allow_for_session) {
    add('session')
  }
  return scopes
}

export interface ApprovalGroup {
  key: string
  toolName: string
  policyId: string | null
  memoryNote: string | null
  items: PendingApprovalItem[]
}

/**
 * Group pending approvals calmly by shared tool + policy while preserving every
 * individual `approval_id` so each permission boundary requires its own confirmation.
 */
export function groupPendingApprovals(approvals: PendingApprovalItem[]): ApprovalGroup[] {
  const map = new Map<string, ApprovalGroup>()
  for (const item of approvals) {
    const key = `${item.call.name}::${item.policy_id ?? 'default'}`
    const existing = map.get(key)
    if (existing) {
      existing.items.push(item)
    } else {
      map.set(key, {
        key,
        toolName: item.call.name,
        policyId: item.policy_id,
        memoryNote: typeof item.scope_offer?.memory === 'string' ? item.scope_offer.memory : null,
        items: [item],
      })
    }
  }
  return Array.from(map.values())
}

export function mergeWorkPages(
  runWork: WorkPage | null | undefined,
  sessionWork: SessionWorkPage | null | undefined,
): WorkNode[] {
  const byId = new Map<string, WorkNode>()
  if (runWork) {
    if (runWork.root) byId.set(runWork.root.work_id, runWork.root)
    for (const item of runWork.items || []) byId.set(item.work_id, item)
  }
  if (sessionWork) {
    for (const item of sessionWork.items || []) {
      if (!byId.has(item.work_id)) byId.set(item.work_id, item)
    }
  }
  return Array.from(byId.values())
}

export interface SessionAttentionGroups {
  needsDecision: SessionState[]
  inProgress: SessionState[]
  focused: SessionState[]
  recent: SessionState[]
  completed: SessionState[]
}

/**
 * Group live sessions by next-actor attention priority per frontend-interaction-design.md:
 * 1) awaiting user decision, 2) Nofy actively advancing, 3) current focus / open threads,
 * 4) closed or archived.
 */
export function classifySessionsByAttention(
  sessions: SessionState[],
  pendingDecisionSessionIds: Set<string>,
  activeSessionId: string,
): SessionAttentionGroups {
  const sorted = [...sessions].sort((a, b) => b.created_at_ms - a.created_at_ms)
  const groups: SessionAttentionGroups = {
    needsDecision: [],
    inProgress: [],
    focused: [],
    recent: [],
    completed: [],
  }
  for (const session of sorted) {
    if (pendingDecisionSessionIds.has(session.session_id)) {
      groups.needsDecision.push(session)
    } else if (session.busy) {
      groups.inProgress.push(session)
    } else if (session.archived || session.lifecycle === 'closed') {
      groups.completed.push(session)
    } else if (session.session_id === activeSessionId) {
      groups.focused.push(session)
    } else {
      groups.recent.push(session)
    }
  }
  return groups
}
