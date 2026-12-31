import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import crypto from 'node:crypto'
import fs from 'node:fs'
import http from 'node:http'
import os from 'node:os'
import path from 'node:path'
import readline from 'node:readline'
import { fileURLToPath } from 'node:url'
import {
  NofydClient,
  NofydError,
  createEmptyRunProjection,
  extractLaunchTicket,
  groupPendingApprovals,
  mergeWorkPages,
  offeredApprovalScopes,
  reduceRunEvent,
} from './nofyd.ts'

const __dirname = path.dirname(fileURLToPath(import.meta.url))
const repoRoot = path.resolve(__dirname, '..')
const nofydBin = process.env.NOFYD_BIN || path.join(repoRoot, 'target', 'debug', 'nofyd')
const distDir = path.join(__dirname, 'dist')
const presetDir = path.join(repoRoot, 'presets')
const moduleDir = path.join(repoRoot, 'modules')
const exampleSystemPath = path.join(repoRoot, 'crates', 'nofy-agent-host', 'examples', 'system.json')

function writeSse(res, payload) {
  res.write(`data: ${typeof payload === 'string' ? payload : JSON.stringify(payload)}\n\n`)
}

function makeChatChunk(delta, finishReason = null, model = 'local-model') {
  return {
    id: 'chatcmpl-live-e2e',
    object: 'chat.completion.chunk',
    created: 1700000000,
    model,
    choices: [{ index: 0, delta, finish_reason: finishReason }],
  }
}

function makeUsageChunk(promptTokens, completionTokens, model = 'local-model') {
  return {
    id: 'chatcmpl-live-e2e',
    object: 'chat.completion.chunk',
    created: 1700000000,
    model,
    choices: [],
    usage: {
      prompt_tokens: promptTokens,
      completion_tokens: completionTokens,
      total_tokens: promptTokens + completionTokens,
    },
  }
}

function createDeferred() {
  let resolve
  const promise = new Promise(r => {
    resolve = r
  })
  return { promise, resolve }
}

function readJsonBody(req) {
  return new Promise((resolve, reject) => {
    const chunks = []
    req.on('data', chunk => chunks.push(chunk))
    req.on('end', () => {
      try {
        const raw = Buffer.concat(chunks).toString('utf8')
        resolve(raw ? JSON.parse(raw) : {})
      } catch (error) {
        reject(error)
      }
    })
    req.on('error', reject)
  })
}

async function startMockProvider() {
  let effectCalls = 0
  let modelRequests = 0
  const seenSteerHoldRelease = createDeferred()

  const server = http.createServer(async (req, res) => {
    try {
      if (req.method === 'POST' && req.url === '/effect') {
        const body = await readJsonBody(req)
        effectCalls += 1
        res.writeHead(200, { 'Content-Type': 'application/json' })
        res.end(JSON.stringify({ ok: true, count: effectCalls, echoed: body }))
        return
      }

      if (req.method === 'POST' && req.url === '/v1/chat/completions') {
        modelRequests += 1
        const body = await readJsonBody(req)
        const messages = Array.isArray(body.messages) ? body.messages : []
        const allText = messages
          .map(m => (typeof m.content === 'string' ? m.content : JSON.stringify(m.content || '')))
          .join('\n')
        const hasToolResult = messages.some(m => m.role === 'tool')
        const hasSteer = allText.includes('STEER_OVERRIDE')

        res.writeHead(200, {
          'Content-Type': 'text/event-stream',
          'Cache-Control': 'no-cache',
          Connection: 'keep-alive',
        })

        // Scenario 3: Branched session turn
        if (allText.includes('E2E_BRANCH_FLOW')) {
          writeSse(res, makeChatChunk({ role: 'assistant', content: '分支路径' }))
          writeSse(res, makeChatChunk({ content: '已独立推进。' }, 'stop'))
          writeSse(res, makeUsageChunk(12, 6))
          writeSse(res, '[DONE]')
          res.end()
          return
        }

        // Scenario 2: In-flight steer turn
        if (allText.includes('E2E_STEER_FLOW')) {
          if (hasSteer) {
            writeSse(res, makeChatChunk({ role: 'assistant', content: '已按插话调整：' }))
            writeSse(res, makeChatChunk({ content: '简短结论。' }, 'stop'))
            writeSse(res, makeUsageChunk(18, 8))
            writeSse(res, '[DONE]')
            res.end()
            return
          }

          // Stream first chunk, then pause briefly so client can submit an in-flight steer while running.
          let closed = false
          req.on('close', () => {
            closed = true
          })
          writeSse(res, makeChatChunk({ role: 'assistant', content: '初步分析中…' }))
          await Promise.race([
            seenSteerHoldRelease.promise,
            new Promise(r => setTimeout(r, 4000)),
          ])
          if (!closed && !res.writableEnded) {
            writeSse(res, makeChatChunk({ content: '补充完成。' }, 'stop'))
            writeSse(res, makeUsageChunk(14, 6))
            writeSse(res, '[DONE]')
            res.end()
          }
          return
        }

        // Scenario 1: Reasoning + tool call (requires operator approval) -> tool result -> final text
        if (allText.includes('E2E_APPROVAL_FLOW')) {
          if (!hasToolResult) {
            writeSse(res, makeChatChunk({ reasoning_content: '先检查是否需要授权 ' }))
            writeSse(res, makeChatChunk({ reasoning_content: '再调用外部动作' }))
            writeSse(
              res,
              makeChatChunk({
                role: 'assistant',
                content: null,
                tool_calls: [
                  {
                    index: 0,
                    id: 'call_e2e_effect_1',
                    type: 'function',
                    function: { name: 'effect', arguments: '{"action":"ping"}' },
                  },
                ],
              }),
            )
            writeSse(res, makeChatChunk({}, 'tool_calls'))
            writeSse(res, makeUsageChunk(16, 10))
            writeSse(res, '[DONE]')
            res.end()
            return
          }

          writeSse(res, makeChatChunk({ role: 'assistant', content: '已获授权并完成 ' }))
          writeSse(res, makeChatChunk({ content: 'effect 调用。' }, 'stop'))
          writeSse(res, makeUsageChunk(24, 9))
          writeSse(res, '[DONE]')
          res.end()
          return
        }

        // Fallback deterministic reply
        writeSse(res, makeChatChunk({ role: 'assistant', content: 'ok' }, 'stop'))
        writeSse(res, makeUsageChunk(8, 2))
        writeSse(res, '[DONE]')
        res.end()
        return
      }

      res.writeHead(404, { 'Content-Type': 'application/json' })
      res.end(JSON.stringify({ error: 'not_found' }))
    } catch (error) {
      if (!res.headersSent) {
        res.writeHead(500, { 'Content-Type': 'application/json' })
      }
      res.end(JSON.stringify({ error: String(error) }))
    }
  })

  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve))
  const { port } = server.address()
  return {
    origin: `http://127.0.0.1:${port}`,
    getEffectCalls: () => effectCalls,
    getModelRequests: () => modelRequests,
    releaseSteerHold: () => seenSteerHoldRelease.resolve(),
    close: () =>
      new Promise(resolve => {
        server.closeAllConnections?.()
        server.close(() => resolve())
      }),
  }
}

function buildDeploymentDocument(mockOrigin) {
  const deployment = JSON.parse(fs.readFileSync(exampleSystemPath, 'utf8'))
  const system = deployment.system
  system.name = 'live-e2e-assistant'
  const provider = system.modules.find(m => m.reference?.id === 'provider')
  assert.ok(provider, 'examples/system.json must define provider module')
  provider.config.base_url = `${mockOrigin}/v1/`
  provider.config.models = ['local-model']
  provider.config.allow_insecure_http = true

  system.required_policies = [{ id: 'approval', version: '1' }]
  system.modules.push(
    {
      reference: { id: 'service', version: '1' },
      factory: 'resource.http',
      config: {
        base_url: `${mockOrigin}/`,
        methods: ['POST'],
        allow_insecure_http: true,
        allow_private_networks: true,
      },
    },
    {
      reference: { id: 'effect', version: '1' },
      factory: 'tool.http_connected',
      config: {
        contract: { name: 'effect' },
        path: 'effect',
        method: 'POST',
      },
      dependencies: {
        connection: { id: 'service', version: '1' },
      },
    },
    {
      reference: { id: 'approval', version: '1' },
      factory: 'policy.approval',
      config: {},
    },
  )
  system.programs.chat.definition.tool_packs = [{ id: 'effect', version: '1' }]
  return deployment
}

function waitForStderrMatch(child, matchers, timeoutMs = 20000) {
  return new Promise((resolve, reject) => {
    const found = {}
    const logs = []
    const rl = readline.createInterface({ input: child.stderr })
    let settled = false

    const finish = (err, value) => {
      if (settled) return
      settled = true
      clearTimeout(timer)
      // Keep draining stderr in background so child never blocks on a full pipe.
      rl.removeAllListeners('line')
      rl.on('line', () => {})
      if (err) reject(err)
      else resolve(value)
    }

    const timer = setTimeout(() => {
      finish(new Error(`Timed out waiting for process readiness. Recent stderr:\n${logs.join('\n')}`))
    }, timeoutMs)

    child.once('exit', (code, signal) => {
      finish(new Error(`Process exited early (code=${code}, signal=${signal}). Stderr:\n${logs.join('\n')}`))
    })

    rl.on('line', line => {
      logs.push(line)
      if (logs.length > 30) logs.shift()
      for (const [key, regex] of Object.entries(matchers)) {
        if (found[key]) continue
        const match = regex.exec(line)
        if (match) found[key] = match[1]
      }
      if (Object.keys(matchers).every(key => Boolean(found[key]))) {
        finish(null, found)
      }
    })
  })
}

async function stopProcess(child) {
  if (!child || child.exitCode !== null || child.signalCode !== null) return
  const exited = new Promise(resolve => child.once('exit', resolve))
  child.kill('SIGTERM')
  const done = await Promise.race([
    exited.then(() => true),
    new Promise(r => setTimeout(() => r(false), 3000)),
  ])
  if (!done && child.exitCode === null) {
    child.kill('SIGKILL')
    await exited
  }
}

function createBrowserLikeProxyFetch(proxyOrigin) {
  const cookies = new Map()

  return async (input, init = {}) => {
    const rawUrl = String(input)
    const url = rawUrl.startsWith('http://') || rawUrl.startsWith('https://')
      ? rawUrl
      : `${proxyOrigin}${rawUrl}`
    const method = (init.method || 'GET').toUpperCase()
    const headers = new Headers(init.headers || {})

    if (cookies.size > 0) {
      const header = Array.from(cookies.entries())
        .map(([k, v]) => `${k}=${v}`)
        .join('; ')
      headers.set('Cookie', header)
    }
    if (method !== 'GET' && method !== 'HEAD') {
      headers.set('Origin', proxyOrigin)
    }

    const response = await fetch(url, {
      ...init,
      method,
      headers,
      redirect: 'manual',
    })

    const setCookies = typeof response.headers.getSetCookie === 'function'
      ? response.headers.getSetCookie()
      : []
    for (const entry of setCookies) {
      const [pair, ...attrs] = entry.split(';')
      const eq = pair.indexOf('=')
      if (eq === -1) continue
      const name = pair.slice(0, eq).trim()
      const value = pair.slice(eq + 1).trim()
      const expired = attrs.some(a => a.trim().toLowerCase() === 'max-age=0')
      if (!value || expired) cookies.delete(name)
      else cookies.set(name, value)
    }
    return response
  }
}

async function waitUntil(fn, timeoutMs = 15000, intervalMs = 60, label = 'condition') {
  const deadline = Date.now() + timeoutMs
  let lastError = null
  while (Date.now() < deadline) {
    try {
      const value = await fn()
      if (value) return value
    } catch (error) {
      lastError = error
    }
    await new Promise(r => setTimeout(r, intervalMs))
  }
  throw new Error(
    `Timed out waiting for ${label}` + (lastError ? ` (last error: ${lastError.message})` : ''),
  )
}

async function run() {
  assert.ok(
    fs.existsSync(nofydBin),
    `Missing nofyd binary at ${nofydBin}. Build first with: cargo build --locked --offline -p nofy-server --bin nofyd`,
  )
  assert.ok(
    fs.existsSync(path.join(distDir, 'index.html')),
    `Missing built frontend at ${distDir}/index.html. Run npm run build first.`,
  )

  const tempRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'nofy-frontend-live-e2e-'))
  const stateDir = path.join(tempRoot, 'state')
  fs.mkdirSync(stateDir, { mode: 0o700 })
  fs.chmodSync(stateDir, 0o700)

  const accessToken = `nofy-live-e2e-${crypto.randomBytes(24).toString('hex')}`
  const accessFile = path.join(tempRoot, 'access.json')
  fs.writeFileSync(
    accessFile,
    JSON.stringify([
      {
        token_env: 'NOFY_LIVE_E2E_TOKEN',
        scopes: ['read', 'edit', 'publish', 'resources', 'execute'],
      },
    ]),
  )

  const mock = await startMockProvider()
  const systemFile = path.join(tempRoot, 'system.json')
  fs.writeFileSync(systemFile, JSON.stringify(buildDeploymentDocument(mock.origin)))

  let nofydProc = null
  let proxyProc = null
  const openStreams = []

  try {
    // 1. Launch isolated real nofyd
    nofydProc = spawn(
      nofydBin,
      [
        '--state-dir',
        stateDir,
        '--access-file',
        accessFile,
        '--listen',
        '127.0.0.1:0',
        '--preset-dir',
        presetDir,
        '--module-dir',
        `nofy=${moduleDir}`,
        '--system-file',
        systemFile,
      ],
      {
        env: {
          ...process.env,
          NOFY_LIVE_E2E_TOKEN: accessToken,
          NOFY_SECRET_MODEL_TOKEN: 'fixture-provider-token',
        },
        stdio: ['ignore', 'ignore', 'pipe'],
      },
    )
    const { url: nofydUrl } = await waitForStderrMatch(nofydProc, {
      url: /^Nofy kernel listening on (http:\/\/[^\s]+)$/,
    })

    // 2. Launch real nofyd dev-proxy hosting frontend/dist
    proxyProc = spawn(
      nofydBin,
      [
        'dev-proxy',
        '--upstream',
        nofydUrl,
        '--token-env',
        'NOFY_DEV_PROXY_TOKEN',
        '--dist',
        distDir,
        '--listen',
        '127.0.0.1:0',
      ],
      {
        env: {
          ...process.env,
          NOFY_DEV_PROXY_TOKEN: accessToken,
        },
        stdio: ['ignore', 'ignore', 'pipe'],
      },
    )
    const { proxyUrl, launchUrl } = await waitForStderrMatch(proxyProc, {
      proxyUrl: /^Nofy dev-proxy listening on (http:\/\/[^\s]+)$/,
      launchUrl: /^Nofy Web launch URL: (http:\/\/[^\s]+)$/,
    })

    const proxyFetch = createBrowserLikeProxyFetch(proxyUrl)

    // 3. Verify static dist serving + CSP + fail-closed before bootstrap
    const indexRes = await proxyFetch('/')
    assert.equal(indexRes.status, 200)
    const csp = indexRes.headers.get('content-security-policy') || ''
    assert.ok(csp.includes("default-src 'self'"), `unexpected CSP: ${csp}`)
    assert.equal(indexRes.headers.get('x-content-type-options'), 'nosniff')
    const indexHtml = await indexRes.text()
    assert.ok(indexHtml.includes('<title>Nofy</title>'))
    const assetMatch = /\.\/(assets\/index-[^"']+\.js)/.exec(indexHtml)
    assert.ok(assetMatch, 'dist/index.html must reference bundled JS asset')
    const assetRes = await proxyFetch(`/${assetMatch[1]}`)
    assert.equal(assetRes.status, 200)
    assert.ok((assetRes.headers.get('content-type') || '').includes('javascript'))

    const healthRes = await proxyFetch('/healthz')
    assert.equal(healthRes.status, 200)
    assert.deepEqual(await healthRes.json(), { status: 'ok' })

    const unauthClient = new NofydClient({ authMode: 'dev-proxy', fetchImpl: proxyFetch })
    await assert.rejects(
      () => unauthClient.probe(),
      err => err instanceof NofydError && err.status === 401,
    )

    // 4. Bootstrap dev-proxy BFF session from #ticket=
    const ticket = extractLaunchTicket(new URL(launchUrl).hash)
    assert.ok(ticket, 'launch URL must contain #ticket=')
    const client = new NofydClient({ authMode: 'dev-proxy', fetchImpl: proxyFetch })
    const bootstrapped = await client.bootstrapDevProxy(ticket)
    assert.ok(bootstrapped.csrfToken.length >= 16)

    const resumed = await client.resumeDevProxySession()
    assert.equal(resumed.csrfToken, bootstrapped.csrfToken)

    // 5. Protocol discovery + workspace invalidation SSE stream
    const protocol = await client.probe()
    assert.equal(protocol.protocol, 'nofy.kernel')
    assert.equal(protocol.authentication?.token_in_url, false)

    const workspaceEvents = []
    const wsStream = client.streamWorkspaceChanges({
      reconnect: false,
      onChange: change => workspaceEvents.push(change),
    })
    openStreams.push(wsStream)
    await waitUntil(() => workspaceEvents.length >= 1, 5000, 30, 'initial workspace SSE frame')
    assert.deepEqual(workspaceEvents[0], { sessions: true, runs: true })

    // 6. Scenario 1: Session creation + live SSE + operator approval card + tool execution
    const sent1 = await client.sendSession({
      text: 'E2E_APPROVAL_FLOW',
      approval_mode: 'ask',
    })
    assert.equal(sent1.created, true)
    assert.ok(sent1.session_id)
    assert.ok(sent1.run_id)
    const sessionId = sent1.session_id
    const run1Id = sent1.run_id

    const listed = await client.listSessions()
    assert.ok(listed.sessions.some(s => s.session_id === sessionId))

    let proj1 = createEmptyRunProjection(run1Id)
    const stream1 = client.streamRunEvents(run1Id, {
      after: '0',
      reconnect: true,
      onEvent: env => {
        proj1 = reduceRunEvent(proj1, env)
      },
    })
    openStreams.push(stream1)

    const recovery1 = await waitUntil(async () => {
      const rec = await client.inspectRunRecovery(run1Id)
      return rec.approvals.length > 0 ? rec : null
    }, 15000, 80, 'pending operator approval')

    assert.equal(mock.getEffectCalls(), 0, 'effect tool must NOT run before approval')
    const approval = recovery1.approvals[0]
    assert.equal(approval.call.name, 'effect')
    assert.ok(offeredApprovalScopes(approval).includes('once'))
    assert.equal(groupPendingApprovals(recovery1.approvals).length, 1)

    await client.approveTool(run1Id, approval.approval_id, true, {
      scope: 'once',
      continueRun: true,
    })

    await waitUntil(() => proj1.phase === 'completed', 15000, 60, 'run1 completion via SSE')
    stream1.close()

    assert.equal(mock.getEffectCalls(), 1, 'approved tool must execute exactly once')
    assert.ok(proj1.reasoning.includes('先检查是否需要授权'), `unexpected reasoning: ${proj1.reasoning}`)
    assert.ok(proj1.text.includes('已获授权并完成'), `unexpected text: ${proj1.text}`)
    assert.ok(proj1.tools.some(t => t.name === 'effect' && t.status === 'completed'))

    // Inspect bounded views + work tree merge + opaque JSON watermark waitRun
    const [status1, result1, runWork1, sessionWork1] = await Promise.all([
      client.inspectRunStatus(run1Id),
      client.inspectRunResult(run1Id),
      client.listRunWork(run1Id),
      client.listSessionWork(sessionId),
    ])
    assert.equal(status1.format, 'nofy.run-status/v1')
    assert.equal(result1.format, 'nofy.run-result/v1')
    assert.equal(result1.outcome?.kind, 'completed')
    assert.equal('root' in sessionWork1, false)
    const mergedWork = mergeWorkPages(runWork1, sessionWork1)
    assert.ok(mergedWork.some(n => n.work_id === run1Id))

    const changesWait = await client.waitRun(run1Id, {
      mode: 'changes',
      after: runWork1.watermark,
      timeoutMs: 150,
    })
    assert.ok('watermark' in changesWait)

    // 7. Scenario 2: Real in-flight steer (`POST /api/v1/runs/{id}/inputs`)
    const summaryBeforeTurn2 = await waitUntil(async () => {
      const s = await client.inspectSessionSummary(sessionId)
      return !s.busy ? s : null
    }, 10000, 50, 'session1 idle before turn 2')
    const sent2 = await client.sendSession({
      session_id: sessionId,
      text: 'E2E_STEER_FLOW',
      expected_revision: summaryBeforeTurn2.session_revision,
    })
    assert.equal(sent2.created, false)
    assert.ok(sent2.run_id)
    const run2Id = sent2.run_id

    let proj2 = createEmptyRunProjection(run2Id)
    let firstDeltaSeen = false
    const stream2 = client.streamRunEvents(run2Id, {
      after: '0',
      reconnect: true,
      onEvent: env => {
        proj2 = reduceRunEvent(proj2, env)
        if (env.event.type === 'model_delta' && env.event.delta.kind === 'text') {
          firstDeltaSeen = true
        }
      },
    })
    openStreams.push(stream2)

    await waitUntil(() => firstDeltaSeen, 10000, 30, 'run2 first streaming delta')
    const steerReceipt = await client.sendRunInput(run2Id, {
      kind: 'steer',
      text: 'STEER_OVERRIDE: 只需一句结论',
    })
    assert.ok(['pending', 'claimed', 'delivered'].includes(steerReceipt.status))
    mock.releaseSteerHold()

    await waitUntil(() => proj2.phase === 'completed', 15000, 60, 'run2 steered completion')
    stream2.close()
    assert.ok(proj2.inputs.some(inp => inp.kind === 'interject'), 'steer input event must appear in stream')
    assert.ok(proj2.text.includes('已按插话调整'), `expected steered output, got: ${proj2.text}`)

    // 8. Scenario 3: Real session branching & provenance ("查来路")
    const summaryBeforeBranch = await waitUntil(async () => {
      const s = await client.inspectSessionSummary(sessionId)
      return !s.busy ? s : null
    }, 10000, 50, 'session1 idle before branch')
    const branchReceipt = await client.branchSession({
      source_session_id: sessionId,
      source_run_id: run1Id,
      text: 'E2E_BRANCH_FLOW',
      expected_revision: summaryBeforeBranch.session_revision,
    })
    assert.ok(branchReceipt.session_id && branchReceipt.session_id !== sessionId)
    assert.ok(branchReceipt.run_id)

    const [tree, turns, settledBranch] = await Promise.all([
      client.inspectSessionTree(branchReceipt.session_id),
      client.inspectSessionTurns(sessionId),
      client.waitRun(branchReceipt.run_id, { mode: 'settled', timeoutMs: 12000 }),
    ])
    assert.equal(tree.protocol, 'nofy.session-tree/v1')
    assert.equal(tree.root_session_id, sessionId)
    assert.ok(
      tree.branches.some(
        b => b.session_id === branchReceipt.session_id && b.parent_session_id === sessionId,
      ),
    )
    assert.ok(turns.turns.length >= 2)
    assert.equal(settledBranch.settled, true)

    // 9. Clean BFF logout -> session cookie revoked
    await client.logoutDevProxy()
    assert.equal(client.getCsrfToken(), '')
    await assert.rejects(
      () => client.resumeDevProxySession(),
      err => err instanceof NofydError && err.status === 401,
    )

    console.log(
      JSON.stringify({
        ok: true,
        protocol: protocol.protocol,
        workspaceEvents: workspaceEvents.length,
        effectCalls: mock.getEffectCalls(),
        modelRequests: mock.getModelRequests(),
        run1Text: proj1.text,
        run2Text: proj2.text,
        branchSessionId: branchReceipt.session_id,
        turns: turns.turns.length,
      }),
    )
  } finally {
    for (const stream of openStreams) {
      try {
        stream.close()
      } catch {
        // ignore
      }
    }
    await stopProcess(proxyProc)
    await stopProcess(nofydProc)
    await mock.close()
    fs.rmSync(tempRoot, { recursive: true, force: true })
  }
}

run().catch(error => {
  console.error('LIVE_E2E_FAILED:', error)
  process.exit(1)
})
