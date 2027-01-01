import assert from 'node:assert/strict'
import http from 'node:http'
import { test } from 'node:test'
import {
  NofydClient,
  NofydError,
  classifySessionsByAttention,
  createEmptyRunProjection,
  extractLaunchTicket,
  formatExactCursor,
  groupPendingApprovals,
  mergeWorkPages,
  offeredApprovalScopes,
  parseSseStream,
  reduceRunEvent,
  type EventEnvelope,
  type PendingApprovalItem,
  type SessionState,
  type SessionWorkPage,
  type WorkNode,
  type WorkPage,
} from './nofyd.ts'

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(status === 204 ? null : JSON.stringify(body), {
    status,
    headers: status === 204 ? {} : { 'Content-Type': 'application/json' },
  })
}

function makeEnvelope(cursor: number | string, event: EventEnvelope['event'], runId = 'run-1'): EventEnvelope {
  return {
    version: 1,
    cursor,
    timestamp_ms: 1700000000000,
    scope: {
      root_run_id: 'run-1',
      run_id: runId,
      thread_id: 'thread-1',
      parent_run_id: runId === 'run-1' ? null : 'run-1',
      node_id: null,
      agent: 'main-agent',
    },
    event,
  }
}

function makeSession(overrides: Partial<SessionState>): SessionState {
  return {
    session_id: 'sess-1',
    revision: '1',
    session_revision: '1',
    policy_revision: '0',
    display_name: null,
    labels: {},
    lifecycle: 'active',
    archived: false,
    busy: false,
    has_queued_input: false,
    root_run_id: 'run-1',
    budget_root_run_id: 'run-1',
    thread_id: 'thread-1',
    system: 'main-agent',
    program: 'main',
    release: 'rel-abc',
    agent_name: 'main-agent',
    pin_mode: { mode: 'follow_active' },
    created_at_ms: 1000,
    active_run_id: null,
    policy: null,
    ...overrides,
  }
}

test('游标校验遵循 ExactU64 规范，拒绝前导零和越界值', () => {
  assert.equal(formatExactCursor(0), '0')
  assert.equal(formatExactCursor('9007199254740993'), '9007199254740993')
  assert.equal(formatExactCursor('9223372036854775807'), '9223372036854775807')
  for (const invalid of ['', '01', '-1', '+1', '9223372036854775808', '1e3']) {
    assert.throws(() => formatExactCursor(invalid), NofydError)
  }
})

test('从 dev-proxy 启动链接片段提取一次性 ticket', () => {
  assert.equal(extractLaunchTicket('#ticket=abc_123'), 'abc_123')
  assert.equal(extractLaunchTicket('#foo=1&ticket=xyz'), 'xyz')
  assert.equal(extractLaunchTicket('#'), null)
  assert.equal(extractLaunchTicket(''), null)
})

test('Bearer 认证头、严格请求字段与所有核心路由与 nofyd 契约一致', async () => {
  const seen: { url: string; method: string; headers: Record<string, string>; body?: Record<string, unknown> }[] = []
  const client = new NofydClient({
    authMode: 'direct',
    endpoint: 'http://127.0.0.1:7331/',
    token: 'secret-token-012345678901234567890123',
    fetchImpl: async (input, init) => {
      const url = String(input)
      const method = init?.method || 'GET'
      const headers = (init?.headers || {}) as Record<string, string>
      const body = init?.body ? (JSON.parse(String(init.body)) as Record<string, unknown>) : undefined
      seen.push({ url, method, headers, body })
      if (url.endsWith('/api/v1/protocol')) return jsonResponse({ protocol: 'nofy.kernel', contract_revision: '1', transports: ['http-sse'] })
      if (url.includes('/api/v1/sessions/send')) return jsonResponse({ session_id: 'sess-1', command_id: body?.idempotency_key, operation: 'session.start', phase: 'accepted', run_id: 'run-1', created: true })
      if (url.includes('/api/v1/sessions/branch')) return jsonResponse({ session_id: 'sess-2', command_id: body?.idempotency_key, operation: 'session.fork', phase: 'accepted', run_id: 'run-2' })
      if (url.includes('/api/v1/runs/run-1/inputs')) return jsonResponse({ sequence: 1, digest: 'd', envelope: { input_id: body?.idempotency_key }, status: 'pending' })
      if (url.includes('/api/v1/runs/run-1/control')) return jsonResponse({ action: 'approve', run_id: 'run-1', approval_id: body?.approval_id, allow: true, scope: body?.scope, continue_run: body?.continue_run })
      return jsonResponse({ sessions: [], next_cursor: null })
    },
  })

  await client.probe()
  await client.listSessions({ limit: 25, includeArchived: true })
  await client.sendSession({ text: '整理一下思路', approval_mode: 'ask', expected_revision: '0' })
  await client.sendRunInput('run-1', { kind: 'steer', text: '先别改代码' })
  await client.approveTool('run-1', 'apr_0123456789abcdef', true, { scope: 'session' })
  await client.branchSession({ source_session_id: 'sess-1', source_run_id: 'run-1', through_message: 2, text: '换个方向试试' })
  await client.waitRun('run-1', { mode: 'events', after: '10', limit: 50, timeoutMs: 5000 })
  await client.listSessionWork('sess-1', { limit: 32 })
  await client.inspectSessionTree('sess-1')
  await client.inspectRunRecovery('run-1')

  assert.equal(seen[0].url, 'http://127.0.0.1:7331/api/v1/protocol')
  assert.equal(seen[0].headers.Authorization, 'Bearer secret-token-012345678901234567890123')
  assert.ok(!seen[0].url.includes('token='))

  assert.equal(seen[1].url, 'http://127.0.0.1:7331/api/v1/sessions?limit=25&include_archived=true')
  assert.match(String(seen[2].body?.idempotency_key), /^web-[0-9a-f]{32}$/)
  assert.deepEqual(seen[2].body, { text: '整理一下思路', approval_mode: 'ask', expected_revision: '0', idempotency_key: seen[2].body?.idempotency_key })
  assert.match(String(seen[3].body?.idempotency_key), /^web-[0-9a-f]{32}$/)
  assert.deepEqual(seen[3].body, { kind: 'steer', text: '先别改代码', idempotency_key: seen[3].body?.idempotency_key })
  assert.deepEqual(seen[4].body, {
    action: 'approve',
    approval_id: 'apr_0123456789abcdef',
    allow: true,
    scope: 'session',
    continue_run: true,
    idempotency_key: seen[4].body?.idempotency_key,
  })
  assert.deepEqual(seen[5].body, {
    source_session_id: 'sess-1',
    source_run_id: 'run-1',
    through_message: 2,
    text: '换个方向试试',
    idempotency_key: seen[5].body?.idempotency_key,
  })
  assert.equal(seen[6].url, 'http://127.0.0.1:7331/api/v1/runs/run-1/wait?mode=events&after=10&limit=50&timeout_ms=5000')
  assert.equal(seen[7].url, 'http://127.0.0.1:7331/api/v1/runs?session_id=sess-1&limit=32')
  assert.equal(seen[8].url, 'http://127.0.0.1:7331/api/v1/sessions/sess-1?view=tree')
  assert.equal(seen[9].url, 'http://127.0.0.1:7331/api/v1/runs/run-1?view=recovery')
})

test('dev-proxy BFF 模式自动携带 x-nofy-csrf 且不在 GET 上发送或泄露 Bearer', async () => {
  const calls: { url: string; method: string; headers: Record<string, string>; credentials?: RequestCredentials }[] = []
  const client = new NofydClient({
    authMode: 'dev-proxy',
    fetchImpl: async (input, init) => {
      const headers = (init?.headers || {}) as Record<string, string>
      calls.push({ url: String(input), method: init?.method || 'GET', headers, credentials: init?.credentials })
      if (String(input) === '/local/bootstrap') return jsonResponse({ csrfToken: 'csrf-xyz' })
      if (String(input) === '/local/logout') return jsonResponse(null, 204)
      const body = init?.body ? JSON.parse(String(init.body)) : {}
      return jsonResponse({ session_id: 'sess-1', command_id: body.idempotency_key, operation: 'session.start', phase: 'accepted' })
    },
  })

  await client.bootstrapDevProxy('launch-ticket-1')
  assert.equal(client.getCsrfToken(), 'csrf-xyz')
  await client.listSessions()
  await client.sendSession({ text: 'hello' })
  await client.logoutDevProxy()
  assert.equal(client.getCsrfToken(), '')

  assert.equal(calls[0].url, '/local/bootstrap')
  assert.equal(calls[0].credentials, 'same-origin')
  assert.equal(calls[1].headers['x-nofy-csrf'], undefined)
  assert.equal(calls[1].headers.Authorization, undefined)
  assert.equal(calls[2].headers['x-nofy-csrf'], 'csrf-xyz')
  assert.equal(calls[3].headers['x-nofy-csrf'], 'csrf-xyz')
})

test('非 2xx 错误解析标准信封（含 409 乐观锁冲突详情与 503 result_unconfirmed）', async () => {
  const client = new NofydClient({
    authMode: 'proxy',
    fetchImpl: async () =>
      jsonResponse(
        {
          error: {
            code: 'conflict',
            message: 'session revision mismatch',
            details: { expected_revision: '2', current_revision: '4' },
          },
        },
        409,
      ),
  })

  await assert.rejects(
    () => client.sendSession({ session_id: 'sess-1', text: 'hi', expected_revision: '2' }),
    (err: unknown) => {
      assert.ok(err instanceof NofydError)
      assert.equal(err.status, 409)
      assert.equal(err.code, 'conflict')
      assert.equal(err.details?.current_revision, '4')
      return true
    },
  )
})

test('parseSseStream 正确处理分片 UTF-8、多行 data、注释心跳与 CRLF', async () => {
  const encoder = new TextEncoder()
  const chunks = [
    ': keep-alive\r\n\r\n',
    'event: runtime\r\nid: 9007199254740993\r\ndata: {"a":',
    '"你好"}\r\n\r\nevent: workspace\ndata: {"sessions":true,\ndata: "runs":false}\n\n',
  ]
  const stream = new ReadableStream<Uint8Array>({
    start(controller) {
      for (const chunk of chunks) controller.enqueue(encoder.encode(chunk))
      controller.close()
    },
  })
  const frames: { event: string; id: string; data: string }[] = []
  await parseSseStream(stream, frame => frames.push(frame))
  assert.deepEqual(frames, [
    { event: 'runtime', id: '9007199254740993', data: '{"a":"你好"}' },
    { event: 'workspace', id: '9007199254740993', data: '{"sessions":true,\n"runs":false}' },
  ])
})

test('真实 loopback HTTP SSE 流支持 Last-Event-ID 断线续传与大游标去重', async () => {
  let streamHits = 0
  const seenLastIds: (string | undefined)[] = []
  const seenAuth: (string | undefined)[] = []

  const server = http.createServer((req, res) => {
    if (req.url?.startsWith('/api/v1/runs/run-1/stream')) {
      streamHits += 1
      seenLastIds.push(req.headers['last-event-id'] as string | undefined)
      seenAuth.push(req.headers.authorization)
      res.writeHead(200, {
        'Content-Type': 'text/event-stream',
        'Cache-Control': 'no-cache',
      })
      if (streamHits === 1) {
        res.write(': heartbeat\n\n')
        res.write(`event: runtime\nid: 9007199254740993\ndata: ${JSON.stringify(makeEnvelope('9007199254740993', { type: 'model_delta', delta: { kind: 'text', text: '第一段' } }))}\n\n`)
        res.end()
      } else {
        // Deliberately resend cursor 9007199254740993 to verify at-least-once dedup, then send 9007199254740994.
        res.write(`event: runtime\nid: 9007199254740993\ndata: ${JSON.stringify(makeEnvelope('9007199254740993', { type: 'model_delta', delta: { kind: 'text', text: '重复不应出现' } }))}\n\n`)
        res.write(`event: runtime\nid: 9007199254740994\ndata: ${JSON.stringify(makeEnvelope('9007199254740994', { type: 'model_delta', delta: { kind: 'text', text: '第二段' } }))}\n\n`)
        res.write(`event: runtime\nid: 9007199254740995\ndata: ${JSON.stringify(makeEnvelope('9007199254740995', { type: 'finished' }))}\n\n`)
        res.end()
      }
      return
    }
    res.writeHead(404).end()
  })

  await new Promise<void>(resolve => server.listen(0, '127.0.0.1', resolve))
  const address = server.address() as { port: number }
  const client = new NofydClient({
    authMode: 'direct',
    endpoint: `http://127.0.0.1:${address.port}`,
    token: 'loopback-token-012345678901234567890123',
  })

  const received: EventEnvelope[] = []
  let projection = createEmptyRunProjection('run-1')
  await new Promise<void>((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error('SSE stream timeout')), 4000)
    const handle = client.streamRunEvents('run-1', {
      reconnect: true,
      reconnectDelayMs: 30,
      onEvent: env => {
        received.push(env)
        projection = reduceRunEvent(projection, env)
        if (env.event.type === 'finished') {
          clearTimeout(timer)
          handle.close()
          resolve()
        }
      },
      onError: err => {
        clearTimeout(timer)
        handle.close()
        reject(err)
      },
    })
  })

  await new Promise<void>(resolve => server.close(() => resolve()))
  assert.equal(streamHits, 2)
  assert.deepEqual(seenLastIds, [undefined, '9007199254740993'])
  assert.equal(seenAuth[0], 'Bearer loopback-token-012345678901234567890123')
  assert.equal(received.length, 3)
  assert.equal(projection.text, '第一段第二段')
  assert.equal(projection.lastCursor, 9007199254740995n)
})

test('reduceRunEvent 准确投影推理流、steer 覆盖、工具进度、输入确认与终态', () => {
  let state = createEmptyRunProjection('run-1')
  const events: EventEnvelope[] = [
    makeEnvelope(1, { type: 'run_started', resume: false }),
    makeEnvelope(2, { type: 'model_started', step: 1 }),
    makeEnvelope(3, { type: 'model_delta', delta: { kind: 'reasoning', text: '先检查配置' } }),
    makeEnvelope(4, { type: 'model_delta', delta: { kind: 'text', text: '旧草稿' } }),
    makeEnvelope(5, { type: 'input', input_id: 'inp-1', sequence: 1, kind: 'interject', status: 'claimed' }),
    makeEnvelope(6, { type: 'model_delta', delta: { kind: 'status', name: 'nofy_model_response_superseded_v1', data: {} } }),
    makeEnvelope(7, { type: 'model_delta', delta: { kind: 'text', text: '按新要求：' } }),
    makeEnvelope(8, { type: 'model_delta', delta: { kind: 'text', text: '已调整。' } }),
    makeEnvelope(9, { type: 'model_completed', output: '按新要求：已调整。' }),
    makeEnvelope(10, { type: 'tool_started', call: { id: 'call-1', name: 'run_command', arguments: { argv: ['pytest'] } } }),
    makeEnvelope(11, { type: 'tool_progress', call_id: 'call-1', progress: { kind: 'text', text: '3 passed' } }),
    makeEnvelope(12, { type: 'tool_completed', call_id: 'call-1', result: { exit_code: 0 }, is_error: false }),
    makeEnvelope(13, { type: 'input', input_id: 'inp-1', sequence: 1, kind: 'interject', status: 'delivered' }),
    makeEnvelope(14, { type: 'terminated', status: 'completed' }),
  ]

  for (const env of events) state = reduceRunEvent(state, env)
  // Replaying an older cursor is strictly a no-op.
  state = reduceRunEvent(state, events[3])

  assert.equal(state.text, '按新要求：已调整。')
  assert.equal(state.reasoning, '')
  assert.equal(state.tools.length, 1)
  assert.equal(state.tools[0].status, 'completed')
  assert.deepEqual(state.tools[0].progress, ['3 passed'])
  assert.equal(state.inputs.length, 1)
  assert.equal(state.inputs[0].status, 'delivered')
  assert.equal(state.phase, 'completed')
  assert.equal(state.eventsCount, 14)
})

test('offeredApprovalScopes 将 runtime thread 映射为协议 workspace 且不伪造未提供的范围', () => {
  const withOffer: PendingApprovalItem = {
    approval_id: 'apr_0000000000000001',
    run_id: 'child-1',
    thread_id: 't-1',
    step: 1,
    call: { id: 'c-1', name: 'run_command', arguments: { argv: ['ls'] } },
    policy_id: 'pol-1',
    can_allow_for_session: true,
    scope_offer: {
      policy_id: 'pol-1',
      scopes: ['once', 'root', 'session', 'thread'],
      memory: 'only this compiled rule and the selected original scope',
    },
  }
  const onceOnly: PendingApprovalItem = {
    ...withOffer,
    approval_id: 'apr_0000000000000002',
    can_allow_for_session: false,
    scope_offer: { scopes: ['once'], memory: 'not_offered' },
  }

  assert.deepEqual(offeredApprovalScopes(withOffer), ['once', 'root', 'session', 'workspace'])
  assert.deepEqual(offeredApprovalScopes(onceOnly), ['once'])

  const grouped = groupPendingApprovals([withOffer, onceOnly])
  assert.equal(grouped.length, 1)
  assert.equal(grouped[0].items.length, 2)
})

test('classifySessionsByAttention 按下一步责任人优先级分组', () => {
  const sDecision = makeSession({ session_id: 's-dec', created_at_ms: 100 })
  const sBusy = makeSession({ session_id: 's-busy', busy: true, created_at_ms: 200 })
  const sFocused = makeSession({ session_id: 's-focus', created_at_ms: 300 })
  const sRecent = makeSession({ session_id: 's-recent', created_at_ms: 400 })
  const sClosed = makeSession({ session_id: 's-closed', lifecycle: 'closed', created_at_ms: 500 })

  const groups = classifySessionsByAttention(
    [sClosed, sRecent, sFocused, sBusy, sDecision],
    new Set(['s-dec']),
    's-focus',
  )
  assert.deepEqual(groups.needsDecision.map(s => s.session_id), ['s-dec'])
  assert.deepEqual(groups.inProgress.map(s => s.session_id), ['s-busy'])
  assert.deepEqual(groups.focused.map(s => s.session_id), ['s-focus'])
  assert.deepEqual(groups.recent.map(s => s.session_id), ['s-recent'])
  assert.deepEqual(groups.completed.map(s => s.session_id), ['s-closed'])
})

test('多步执行下 steer 覆盖只清除当前步草稿，保留前序已提交段落', () => {
  let state = createEmptyRunProjection('run-multi')
  const seq: EventEnvelope[] = [
    makeEnvelope(1, { type: 'run_started', resume: false }),
    makeEnvelope(2, { type: 'model_started', step: 1 }),
    makeEnvelope(3, { type: 'model_delta', delta: { kind: 'text', text: '第一步结论。' } }),
    makeEnvelope(4, { type: 'model_completed', output: '第一步结论。' }),
    makeEnvelope(5, { type: 'model_started', step: 2 }),
    makeEnvelope(6, { type: 'model_delta', delta: { kind: 'text', text: '被撤回的草稿' } }),
    makeEnvelope(7, { type: 'model_delta', delta: { kind: 'status', name: 'nofy_model_response_superseded_v1', data: {} } }),
    makeEnvelope(8, { type: 'model_delta', delta: { kind: 'text', text: '第二步最终结论。' } }),
    makeEnvelope(9, { type: 'model_completed', output: '第二步最终结论。' }),
  ]
  for (const env of seq) state = reduceRunEvent(state, env)
  assert.equal(state.text, '第一步结论。\n\n第二步最终结论。')
})

test('workspace/changes SSE 流接收初始对账信号与后续增量失效事件', async () => {
  const server = http.createServer((req, res) => {
    if (req.url === '/api/v1/workspace/changes') {
      res.writeHead(200, { 'Content-Type': 'text/event-stream' })
      res.write('event: workspace\ndata: {"sessions":true,"runs":true}\n\n')
      setTimeout(() => {
        res.write('event: workspace\ndata: {"sessions":false,"runs":true}\n\n')
        res.end()
      }, 20)
      return
    }
    res.writeHead(404).end()
  })
  await new Promise<void>(resolve => server.listen(0, '127.0.0.1', resolve))
  const address = server.address() as { port: number }
  const client = new NofydClient({
    authMode: 'direct',
    endpoint: `http://127.0.0.1:${address.port}`,
    token: 'workspace-token-012345678901234567890123',
  })

  const changes: { sessions: boolean; runs: boolean }[] = []
  await new Promise<void>((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error('workspace stream timeout')), 3000)
    const handle = client.streamWorkspaceChanges({
      reconnect: false,
      onChange: ev => {
        changes.push(ev)
        if (changes.length === 2) {
          clearTimeout(timer)
          handle.close()
          resolve()
        }
      },
      onError: err => {
        clearTimeout(timer)
        handle.close()
        reject(err)
      },
    })
  })
  await new Promise<void>(resolve => server.close(() => resolve()))
  assert.deepEqual(changes, [
    { sessions: true, runs: true },
    { sessions: false, runs: true },
  ])
})

test('SessionWorkPage(无 root) 与 listRunWork(含 Stage F 附属命令) 正确合并，且 waitRun changes 接受 JSON 水位游标', async () => {
  const seenUrls: string[] = []
  const makeWorkNode = (overrides: Partial<WorkNode>): WorkNode => ({
    work_id: 'run-1',
    run_id: 'run-1',
    root_run_id: 'run-1',
    parent_work_id: null,
    kind: 'agent',
    name: 'main',
    status: 'running',
    native_status: 'running',
    revision: '1',
    node_id: null,
    workflow: null,
    blocked_by: null,
    actions: ['cancel'],
    cancellation_pending: false,
    ...overrides,
  })
  const rootNode = makeWorkNode({ work_id: 'run-1', run_id: 'run-1' })
  const attachedCmd = makeWorkNode({
    work_id: 'attached-cmd-1',
    run_id: 'attached-cmd-1',
    parent_work_id: 'run-1',
    kind: 'tool',
    name: 'run_command',
    status: 'waiting',
    blocked_by: { kind: 'approval', run_id: 'attached-cmd-1', call_id: 'call-9' },
  })
  const bgWork = makeWorkNode({
    work_id: 'bg-work-1',
    run_id: 'bg-work-1',
    root_run_id: 'bg-work-1',
    parent_work_id: 'run-1',
    kind: 'agent',
    name: 'background-check',
  })

  const runWorkResp: WorkPage = {
    protocol: 'nofy.work-page/v1',
    root: rootNode,
    items: [attachedCmd],
    next_cursor: null,
    watermark: '[1,"root","run-1","1"]',
  }
  const sessionWorkResp: SessionWorkPage = {
    session_id: 'sess-1',
    items: [rootNode, bgWork],
    next_cursor: null,
    watermark: '[1,"session","sess-1","2"]',
  }

  const client = new NofydClient({
    authMode: 'proxy',
    fetchImpl: async input => {
      const url = String(input)
      seenUrls.push(url)
      if (url.includes('run_id=run-1')) return jsonResponse(runWorkResp)
      if (url.includes('session_id=sess-1')) return jsonResponse(sessionWorkResp)
      return jsonResponse({ changes: [], watermark: '[1,"root","run-1","2"]', more: false })
    },
  })

  const sessionPage = await client.listSessionWork('sess-1', { limit: 64 })
  assert.equal('root' in sessionPage, false)
  const runPage = await client.listRunWork('run-1', { limit: 64 })
  const merged = mergeWorkPages(runPage, sessionPage)
  assert.deepEqual(
    merged.map(n => n.work_id),
    ['run-1', 'attached-cmd-1', 'bg-work-1'],
  )
  assert.deepEqual(
    mergeWorkPages(null, sessionPage).map(n => n.work_id),
    ['run-1', 'bg-work-1'],
  )

  const watermark = '[1,"root","run-1","0"]'
  await client.waitRun('run-1', { mode: 'changes', after: watermark, workIds: ['attached-cmd-1'] })
  assert.equal(
    seenUrls[2],
    `/api/v1/runs/run-1/wait?mode=changes&after=${encodeURIComponent(watermark)}&work_ids=attached-cmd-1`,
  )
  await assert.rejects(
    () => client.waitRun('run-1', { mode: 'events', after: '01' }),
    NofydError,
  )
})

test('写回执不完整、连接中断、裸503保留原 key；明确拒绝不是成功', async () => {
  const keys: string[] = []
  let attempts = 0
  const client = new NofydClient({
    authMode: 'proxy',
    fetchImpl: async (_input, init) => {
      const body = JSON.parse(String(init?.body))
      keys.push(body.idempotency_key)
      attempts += 1
      if (attempts === 1) return new Response('<html>', {status: 200})
      if (attempts === 2) throw new TypeError('response lost')
      if (attempts === 3) return new Response('proxy failed', {status: 503})
      if (attempts === 4) return jsonResponse({session_id: 's', command_id: 'wrong', phase: 'applied'})
      return jsonResponse({session_id: 's', command_id: body.idempotency_key, phase: 'rejected',
        error: {code:'policy_invalid',message:'invalid policy result'}})
    },
  })
  for (let i = 0; i < 4; i += 1) {
    await assert.rejects(() => client.sendSession({text:'audit'}), (e: unknown) => {
      assert.ok(e instanceof NofydError)
      assert.equal(e.code, 'result_unconfirmed')
      assert.equal((e.details?.refs as Record<string,unknown>).idempotency_key, keys[0])
      return true
    })
  }
  await assert.rejects(() => client.sendSession({text:'audit'}), (e: unknown) => {
    assert.ok(e instanceof NofydError)
    assert.equal(e.code, 'policy_invalid')
    assert.equal(e.message, 'invalid policy result')
    return true
  })
  assert.equal(new Set(keys).size, 1)
})

test('SSE 损坏帧后不跳过游标，重连从上次有效观察继续', async () => {
  const requests: string[] = []
  const seen: string[] = []
  const errors: string[] = []
  const client = new NofydClient({
    authMode: 'proxy',
    fetchImpl: async input => {
      requests.push(String(input))
      if (requests.length === 1) return new Response(
        'id: 1\nevent: runtime\ndata: invalid-json\n\nid: 2\nevent: runtime\ndata: ' +
        JSON.stringify(makeEnvelope('2', {type:'finished'})) + '\n\n')
      return new Response('', {status:401})
    },
  })
  await new Promise<void>(resolve => {
    client.streamRunEvents('run-1', {
      reconnectDelayMs: 1,
      onEvent: event => seen.push(String(event.cursor)),
      onError: error => errors.push(error.code),
      onStatus: status => { if (status === 'closed') resolve() },
    })
  })
  assert.deepEqual(seen, [])
  assert.deepEqual(errors, ['unsupported_protocol','http_401'])
  assert.ok(requests[1].includes('after=0'))
})

test('SSE EOF 截断帧不会作为完整观察投递', async () => {
  const seen: string[] = []
  const stream = new Response('id: 1\nevent: runtime\ndata: {"partial": true}').body!
  await assert.rejects(() => parseSseStream(stream, frame => seen.push(frame.data)), NofydError)
  assert.deepEqual(seen, [])
})


test('策略 admission rejected 但 evaluator 效果未确认时保留原回执和 key', async () => {
  const keys: string[] = []
  const client = new NofydClient({
    authMode: 'proxy',
    fetchImpl: async (_input, init) => {
      if (init?.method === 'POST') keys.push(JSON.parse(String(init.body)).idempotency_key)
      return jsonResponse({session_id:'s', command_id:keys[0], phase:'rejected',
        error:{code:'policy_evaluation_unconfirmed', message:'policy effect unknown'}})
    },
  })
  const verify = (error: unknown) => {
    assert.ok(error instanceof NofydError)
    assert.equal(error.code, 'result_unconfirmed')
    assert.equal(error.details?.native_code, 'policy_evaluation_unconfirmed')
    assert.equal((error.details?.refs as Record<string, unknown>).idempotency_key, keys[0])
    assert.equal((error.details?.receipt as Record<string, unknown>).phase, 'rejected')
    return true
  }
  await assert.rejects(() => client.sendSession({session_id:'s', text:'audit'}), verify)
  await assert.rejects(() => client.inspectSessionCommand('s', keys[0]), verify)
  await assert.rejects(() => client.sendSession({session_id:'s', text:'audit'}), verify)
  assert.equal(keys.length, 2)
  assert.equal(new Set(keys).size, 1)
})
