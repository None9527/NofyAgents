import { useState } from 'react'
import { Check, Plug, PlugZap, RefreshCw, ShieldAlert } from 'lucide-react'
import {
  NofydClient,
  NofydError,
  type ApprovalMode,
  type AuthMode,
  type ConnectionConfig,
} from './nofyd.ts'

interface ConnectionSettingsProps {
  config: ConnectionConfig
  csrfToken?: string
  onApply: (next: ConnectionConfig) => void
  onLogoutDevProxy?: () => Promise<void>
}

export function ConnectionSettings({
  config,
  csrfToken,
  onApply,
  onLogoutDevProxy,
}: ConnectionSettingsProps) {
  const [draft, setDraft] = useState<ConnectionConfig>(config)
  const [showAdvanced, setShowAdvanced] = useState(
    Boolean(config.system || config.program || config.approvalMode),
  )
  const [testing, setTesting] = useState(false)
  const [probeState, setProbeState] = useState<{ ok: boolean; text: string } | null>(null)

  const dirty =
    draft.mode !== config.mode ||
    draft.authMode !== config.authMode ||
    draft.endpoint !== config.endpoint ||
    draft.token !== config.token ||
    (draft.system || '') !== (config.system || '') ||
    (draft.program || '') !== (config.program || '') ||
    draft.approvalMode !== config.approvalMode

  const update = (patch: Partial<ConnectionConfig>) => {
    setDraft(old => ({ ...old, ...patch }))
    setProbeState(null)
  }

  const testConnection = async () => {
    setTesting(true)
    setProbeState(null)
    try {
      const client = new NofydClient({
        authMode: draft.authMode,
        endpoint: draft.endpoint,
        token: draft.token,
        csrfToken,
      })
      if (draft.authMode === 'dev-proxy' && !csrfToken) {
        await client.resumeDevProxySession()
      }
      const info = await client.probe()
      const scopes = info.scopes?.length ? ` · 权限: ${info.scopes.join(', ')}` : ''
      setProbeState({ ok: true, text: `已连接 ${info.protocol} (rev ${info.contract_revision})${scopes}` })
    } catch (error) {
      const msg =
        error instanceof NofydError
          ? error.message
          : error instanceof Error
            ? error.message
            : '连接失败'
      setProbeState({ ok: false, text: msg })
    } finally {
      setTesting(false)
    }
  }

  const authChoices: [AuthMode, string, string][] = [
    ['proxy', '开发代理 (/api)', '通过同源 Vite 代理连接本机 nofyd，绕过跨域限制'],
    ['dev-proxy', 'dev-proxy (BFF)', '由 nofyd dev-proxy 托管静态页并自动使用 Cookie + CSRF'],
    ['direct', '直连端点', '直连同源或带 CORS 的自定义 nofyd 地址'],
  ]

  return (
    <div className="conn-box">
      <div className="mode-switch" role="tablist" aria-label="运行模式">
        <button
          role="tab"
          aria-selected={draft.mode === 'offline'}
          className={draft.mode === 'offline' ? 'active' : ''}
          onClick={() => update({ mode: 'offline' })}
        >
          <Plug size={15} />
          本地原型（离线）
        </button>
        <button
          role="tab"
          aria-selected={draft.mode === 'live'}
          className={draft.mode === 'live' ? 'active' : ''}
          onClick={() => update({ mode: 'live' })}
        >
          <PlugZap size={15} />
          连接 nofyd（实时）
        </button>
      </div>

      {draft.mode === 'offline' ? (
        <p className="local">
          零后端独立运行：所有想法、拆分与主题提醒只保存在当前浏览器本地，不访问网络。
        </p>
      ) : (
        <div className="conn-fields">
          <div className="auth-pills" role="radiogroup" aria-label="连接方式">
            {authChoices.map(([mode, title, desc]) => (
              <button
                key={mode}
                type="button"
                role="radio"
                aria-checked={draft.authMode === mode}
                className={'auth-pill' + (draft.authMode === mode ? ' picked' : '')}
                onClick={() => update({ authMode: mode })}
              >
                <strong>{title}</strong>
                <small>{desc}</small>
              </button>
            ))}
          </div>

          {draft.authMode === 'direct' && (
            <label className="field-group">
              <span>nofyd 端点</span>
              <input
                type="url"
                value={draft.endpoint}
                placeholder="http://127.0.0.1:7331"
                onChange={event => update({ endpoint: event.target.value })}
              />
              <small>
                注意：nofyd 默认不输出 CORS 响应头，浏览器跨域直连会被拦截；本地开发推荐使用「开发代理 (/api)」或 `nofyd dev-proxy`。
              </small>
            </label>
          )}

          {draft.authMode !== 'dev-proxy' && (
            <label className="field-group">
              <span>Bearer 访问令牌（可选）</span>
              <input
                type="password"
                autoComplete="off"
                value={draft.token}
                placeholder="若 Vite 代理已注入 NOFYD_TOKEN 可留空"
                onChange={event => update({ token: event.target.value })}
              />
              <small>仅暂存于当前标签页的 sessionStorage，不会写入 URL，也不会持久化到磁盘。</small>
            </label>
          )}

          {draft.authMode === 'dev-proxy' && (
            <p className="local">
              通过 <code>nofyd dev-proxy</code> 启动链接 <code>/#ticket=...</code> 打开时会自动完成会话引导，并在所有写操作携带 <code>x-nofy-csrf</code>。
            </p>
          )}

          <button
            type="button"
            className="text-toggle"
            onClick={() => setShowAdvanced(open => !open)}
          >
            {showAdvanced ? '收起默认目标选项' : '展开默认目标与授权选项（可选）'}
          </button>

          {showAdvanced && (
            <div className="conn-advanced">
              <label className="field-group">
                <span>System 名称（留空则使用默认激活发布）</span>
                <input
                  value={draft.system || ''}
                  placeholder="例如 main-agent"
                  onChange={event => update({ system: event.target.value || undefined })}
                />
              </label>
              <label className="field-group">
                <span>Program 名称（留空默认 main）</span>
                <input
                  value={draft.program || ''}
                  placeholder="例如 main"
                  onChange={event => update({ program: event.target.value || undefined })}
                />
              </label>
              <label className="field-group">
                <span>授权模式</span>
                <select
                  value={draft.approvalMode || ''}
                  onChange={event => {
                    const value = event.target.value
                    update({
                      approvalMode:
                        value === 'ask' || value === 'auto' || value === 'full_access'
                          ? (value as ApprovalMode)
                          : undefined,
                    })
                  }}
                >
                  <option value="">跟随服务端默认策略</option>
                  <option value="ask">ask（需要确认）</option>
                  <option value="auto">auto（受保护自动）</option>
                  <option value="full_access">full_access（完全授权）</option>
                </select>
              </label>
            </div>
          )}

          {probeState && (
            <div className={'probe-result ' + (probeState.ok ? 'ok' : 'fail')} role="status">
              {probeState.ok ? <Check size={15} /> : <ShieldAlert size={15} />}
              <span>{probeState.text}</span>
            </div>
          )}
        </div>
      )}

      <div className="conn-actions">
        {draft.mode === 'live' && (
          <button type="button" className="soft" disabled={testing} onClick={() => void testConnection()}>
            <RefreshCw size={14} className={testing ? 'spin' : ''} />
            {testing ? '检测中…' : '测试连接'}
          </button>
        )}
        {draft.mode === 'live' && draft.authMode === 'dev-proxy' && csrfToken && onLogoutDevProxy && (
          <button type="button" className="soft" onClick={() => void onLogoutDevProxy()}>
            退出 BFF 会话
          </button>
        )}
        <button
          type="button"
          className="primary"
          disabled={!dirty && draft.mode === config.mode}
          onClick={() => onApply(draft)}
        >
          {draft.mode !== config.mode ? (draft.mode === 'live' ? '切换到实时模式' : '切换到离线原型') : '保存连接设置'}
        </button>
      </div>
    </div>
  )
}
