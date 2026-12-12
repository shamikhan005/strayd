import { useEffect, useRef, useState } from 'react'
import { createRoot } from 'react-dom/client'
import {
  Activity, ArrowDown, ArrowUp, Check, ChevronDown, ChevronRight, CircleDollarSign,
  Copy, Database, GitBranch, GitCommitHorizontal, GitCompare, Gauge, Info, Layers,
  Monitor, Network, PanelRight, RefreshCw, Search, SquareTerminal, X,
} from 'lucide-react'
import { get, useSnapshot, type Handoff, type Hit, type Orphan, type Session, type Snapshot } from './api'
import './style.css'

const tabs = [
  { name: 'Fleet', icon: Layers },
  { name: 'Orphans', icon: Network },
  { name: 'Search', icon: Search },
] as const
type View = typeof tabs[number]['name']
type Inspect = (id: string) => void
const explanation = 'Estimated pay-as-you-go API value — flat-rate subscriptions billed separately.'
const number = new Intl.NumberFormat('en-US')
const dollars = new Intl.NumberFormat('en-US', { style: 'currency', currency: 'USD' })
const usd = (n: number) => n > 0 && n < 0.01 ? '<$0.01' : dollars.format(n)
const tokens = (total: number) => total > 0 ? number.format(total) : '-'
const hasUsage = (s: Session) => s.total_tokens > 0
const hasCost = (s: Session) => hasUsage(s) && s.priced
const exactCost = (s: Session) => '$' + s.est_cost_usd.toFixed(6)
const repo = (s: Session) => s.location.split(/[\\/]/).filter(Boolean).pop() || s.session_id

function timestamp(at: string) {
  return Number.isFinite(Date.parse(at)) ? new Date(at).toLocaleString() : '—'
}

function elapsed(at: string) {
  const seconds = Math.floor((Date.now() - Date.parse(at)) / 1000)
  if (!Number.isFinite(seconds)) return '—'
  if (seconds < 5) return 'now'
  if (seconds < 60) return seconds + 's ago'
  if (seconds < 3600) return Math.floor(seconds / 60) + 'm ago'
  if (seconds < 86400) return Math.floor(seconds / 3600) + 'h ago'
  return Math.floor(seconds / 86400) + 'd ago'
}

function cacheHit(sessions: Session[]) {
  let reads = 0, total = 0
  for (const s of sessions) {
    if (!hasUsage(s)) continue
    reads += s.cache_read_tokens
    total += s.input_tokens + s.cache_read_tokens + s.cache_creation_tokens
  }
  return total ? (reads * 100 / total).toFixed(1) + '%' : '-'
}

function Overview({ data }: { data?: Snapshot }) {
  const totals = data?.totals
  const counts = [
    ['working', 'Active', totals?.active],
    ['waiting', 'Waiting', totals?.waiting],
    ['looping', 'Looping', totals?.looping],
    ['orphan', 'Orphans', totals?.orphans],
  ] as const
  return <div className="telemetry">
    <div><span><Activity/>Tokens</span><strong>{tokens(totals?.total_tokens ?? 0)}</strong></div>
    <div>
      <span><CircleDollarSign/>API equiv.
        <button className="info" aria-label={explanation}><Info/><span role="tooltip">{explanation}</span></button>
      </span>
      <strong>{data?.sessions.some(hasCost) ? usd(data.totals.est_cost_usd) : '-'}</strong>
    </div>
    <div title="Cache reads divided by all input tokens, including cache writes">
      <span><Gauge/>Cache hit %</span><strong>{cacheHit(data?.sessions ?? [])}</strong>
    </div>
    {counts.map(([state, label, count]) => <div key={state} className={count ? state : 'idle'}>
      <span><i/>{label}</span><strong>{count ?? '—'}</strong>
    </div>)}
  </div>
}

function Status({ session: s }: { session: Session }) {
  return <span className={'status ' + s.status} title={s.consecutive_errors + ' consecutive errors'}>
    <i/>{s.status}
  </span>
}

function Branch({ name }: { name: string | null }) {
  return name && <span className="tag branch" title={name}><GitBranch/><span className="clip">{name}</span></span>
}

const harnesses = new Map([
  ['claude', { label: 'Claude', path: 'M8 1v14M1 8h14M4.5 2l7 12M2 4.5l12 7M2 11.5l12-7M4.5 14l7-12' }],
  ['codex', { label: 'Codex', path: 'M3 2h10q2 0 2 2v8q0 2-2 2H3q-2 0-2-2V4q0-2 2-2ZM4 5.5 6.5 8 4 10.5M8.5 10.5H12' }],
  ['antigravity', { label: 'Antigravity', path: 'M1.5 13C5 13 5.5 2.5 8 2.5S11 13 14.5 13M5.5 11.5Q8 8 10.5 11.5' }],
  ['opencode', { label: 'OpenCode', path: 'M2 1.5h12v13H2zM5.5 5h5v6h-5zM5.5 9h5' }],
  ['gemini', { label: 'Gemini', path: 'M8 1Q9 7 15 8Q9 9 8 15Q7 9 1 8Q7 7 8 1Z' }],
  ['cursor', { label: 'Cursor / Grok', path: 'M2 1.5 14.5 7 9 9l-2 5.5ZM9 9l5 5' }],
])

function Harness({ name }: { name: string }) {
  const harness = harnesses.get(name)
  return <span className="harness">
    {harness ? <svg viewBox="0 0 16 16" aria-hidden="true"><path d={harness.path}/></svg> : <SquareTerminal aria-hidden="true"/>}
    {harness?.label ?? name}
  </span>
}

function Segments({ label, options, value, change }: {
  label: string, options: string[], value: string, change: (value: string) => void
}) {
  return <div className="segments" role="group" aria-label={'Filter by ' + label}>
    {['', ...options].map(option => <button key={option} aria-pressed={value === option}
      onClick={() => change(option)}>
      {label === 'harness' && option ? <Harness name={option}/> : option === 'working' ? 'Active' : option || 'All'}
    </button>)}
  </div>
}

type SortKey = 'total_tokens' | 'est_cost_usd' | 'last_event_at'

function Fleet({ sessions, inspect }: { sessions: Session[], inspect: Inspect }) {
  const [filter, setFilter] = useState('')
  const [status, setStatus] = useState('')
  const [selectedHarness, setHarness] = useState('')
  const available = new Set(sessions.map(s => s.harness))
  const options = [...harnesses.keys()].filter(name => available.has(name))
  const harness = options.includes(selectedHarness) ? selectedHarness : ''
  const [limit, setLimit] = useState(50)
  const [sort, setSort] = useState<SortKey>('last_event_at')
  const [descending, setDescending] = useState(true)
  const query = filter.trim().toLowerCase()
  const rows = sessions.filter(s => (!status || s.status === status) && (!harness || s.harness === harness) &&
    (!query || [s.location, s.cwd, s.git_branch, s.model, s.session_id].some(t => t?.toLowerCase().includes(query))))
  if (sort !== 'last_event_at' || !descending) {
    rows.sort((a, b) => {
      if (sort === 'est_cost_usd' && hasCost(a) !== hasCost(b)) return hasCost(a) ? -1 : 1
      if (sort === 'total_tokens' && hasUsage(a) !== hasUsage(b)) return hasUsage(a) ? -1 : 1
      const order = sort === 'last_event_at' ? a[sort].localeCompare(b[sort]) : a[sort] - b[sort]
      return descending ? -order : order
    })
  }

  function heading(key: SortKey, label: string) {
    const selected = key === sort
    return <th className={'right ' + key} aria-sort={selected ? descending ? 'descending' : 'ascending' : undefined}>
      <button title={key === 'est_cost_usd' ? explanation : 'Sort by ' + label} onClick={() => {
        setDescending(!selected || !descending)
        setSort(key)
      }}>
        {selected && (descending ? <ArrowDown/> : <ArrowUp/>)}{label}
      </button>
    </th>
  }

  return <>
    <div className="toolbar">
      <label className="field"><Search/><input type="search" aria-label="Filter sessions"
        value={filter} placeholder="Filter repo, model, branch..." onChange={e => setFilter(e.target.value)}/></label>
      <Segments label="status" options={['working', 'waiting', 'looping', 'idle']} value={status} change={setStatus}/>
      <Segments label="harness" options={options} value={harness} change={setHarness}/>
    </div>
    <div className="scroll">
      <table className="fleet" aria-label="Sessions">
        <thead><tr>
          <th>Status</th><th>Repository / Branch</th><th>Harness</th><th>Model</th>
          {heading('total_tokens', 'Tokens')}{heading('est_cost_usd', 'API equiv.')}{heading('last_event_at', 'Last event')}
          <th aria-label="Inspect"/>
        </tr></thead>
        <tbody>{rows.slice(0, limit).map(s => <tr key={s.session_id} onClick={() => inspect(s.session_id)}>
          <td><Status session={s}/></td>
          <td><div className="repository">
            <button className="clip" title={s.location || s.session_id} aria-haspopup="dialog"
              aria-label={'Inspect ' + repo(s) + ' ' + s.session_id}>{repo(s)}</button>
            <Branch name={s.git_branch}/>
          </div></td>
          <td><Harness name={s.harness}/></td>
          <td className="mono secondary clip" title={s.model}>{s.model || '—'}</td>
          <td className="num">{tokens(s.total_tokens)}</td>
          <td className="num" title={hasCost(s) ? exactCost(s) : s.total_tokens ? 'Unpriced model' : 'No usage reported'}>
            {hasCost(s) ? usd(s.est_cost_usd) : '-'}
          </td>
          <td className="right muted" title={timestamp(s.last_event_at)}>{elapsed(s.last_event_at)}</td>
          <td><ChevronRight className="chevron"/></td>
        </tr>)}</tbody>
      </table>
    </div>
    {!rows.length && <div className="empty">
      <Layers/>
      {sessions.length ? <>No matching sessions<button onClick={() => {setFilter(''); setStatus(''); setHarness('')}}>Clear filters</button></>
        : <>No sessions yet<span>Waiting for local session data.</span></>}
    </div>}
    {rows.length > limit && <button className="more" onClick={() => setLimit(limit + 50)}>Show more <ChevronDown/></button>}
    {rows.length > 0 && <div className="summary">{Math.min(rows.length, limit)} of {sessions.length} sessions</div>}
  </>
}

function CopyButton({ text, label, primary = false }: { text: string, label: string, primary?: boolean }) {
  const [state, setState] = useState<'ready' | 'copied' | 'manual'>('ready')
  useEffect(() => {
    if (state !== 'copied') return
    const timer = setTimeout(() => setState('ready'), 1800)
    return () => clearTimeout(timer)
  }, [state])
  async function copy() {
    try {
      await navigator.clipboard.writeText(text)
      setState('copied')
    } catch {
      setState('manual')
    }
  }
  return <>
    <button className={primary ? 'primary' : 'short-id'} title={primary ? label : 'Copy session ID · ' + text}
      onClick={copy} aria-live="polite">
      {state === 'copied' ? <><Check/>Copied</> : <><Copy/>{label}</>}
    </button>
    {state === 'manual' && <label className="fallback">Clipboard unavailable. Copy the selected text.
      <textarea autoFocus readOnly value={text} onFocus={e => e.target.select()}/>
    </label>}
  </>
}

function GitHandoff({ id }: { id: string }) {
  const [handoff, setHandoff] = useState<Handoff>()
  const [error, setError] = useState(false)
  const [refresh, setRefresh] = useState(0)
  useEffect(() => {
    const controller = new AbortController()
    setError(false)
    setHandoff(undefined)
    get<Handoff>('sessions/' + encodeURIComponent(id) + '/handoff', controller.signal)
      .then(data => { if (!controller.signal.aborted) setHandoff(data) })
      .catch(() => { if (!controller.signal.aborted) setError(true) })
    return () => controller.abort()
  }, [id, refresh])
  const sections = [
    ['git_status', 'Working tree', 'Clean', GitBranch],
    ['commits', 'Recent commits since start', 'No commits', GitCommitHorizontal],
    ['diff_stat', 'Unstaged diff stat', 'No changes', GitCompare],
  ] as const
  return <section className="handoff">
    <div className="section-title">
      <h2>Git handoff</h2>
      <button aria-label="Refresh Git handoff" title="Refresh Git handoff" disabled={!handoff && !error}
        onClick={() => setRefresh(refresh + 1)}><RefreshCw/></button>
    </div>
    {handoff ? <>
      {sections.map(([key, title, empty, Icon]) => <div key={key}>
        <h3><Icon/>{title}</h3>
        <pre>{handoff.unavailable.includes(key) ? 'Unavailable' : handoff[key] || empty}</pre>
      </div>)}
      <CopyButton text={handoff.markdown} label="Copy Markdown Handoff" primary/>
    </> : <p role="status">{error ? 'Could not load the handoff. Try refreshing.' : 'Reading Git status…'}</p>}
  </section>
}

function Breakdown({ session: s }: { session: Session }) {
  const parts = [
    ['Uncached input', s.input_tokens, 'input'],
    ['Cache read', s.cache_read_tokens, 'read'],
    ['Cache creation', s.cache_creation_tokens, 'write'],
    ['Output', s.output_tokens, 'output'],
  ] as const
  return <section>
    <div className="section-title"><h2>Token breakdown</h2><code>{tokens(s.total_tokens)}</code></div>
    {hasUsage(s) && <svg className="breakdown" viewBox="0 0 100 1" preserveAspectRatio="none" aria-hidden="true">
      {parts.map(([label, count, key], i) => {
        const offset = parts.slice(0, i).reduce((sum, part) => sum + part[1], 0)
        const scale = 100 / s.total_tokens
        return <rect key={key} className={key} x={offset * scale} width={count * scale} height="1"/>
      })}
    </svg>}
    <dl>
      {hasUsage(s) && parts.map(([label, count, key]) => <div key={key}>
        <dt><span className={'swatch ' + key}/>{label}</dt><dd>{number.format(count)}</dd>
      </div>)}
      <div><dt>Cache hit</dt><dd>{cacheHit([s])}</dd></div>
      <div title={explanation}><dt>API equiv.</dt><dd>{hasCost(s) ? exactCost(s) : '-'}</dd></div>
    </dl>
  </section>
}

function Inspector({ session: s, close }: { session: Session, close: () => void }) {
  const dialog = useRef<HTMLDialogElement>(null)
  useEffect(() => {
    const node = dialog.current!
    node.showModal()
    return () => node.close()
  }, [])
  return <dialog ref={dialog} aria-label="Session inspector" onCancel={close}
    onClick={e => { if (e.target === e.currentTarget) close() }}>
    <div className="drawer">
      <div className="drawer-bar">
        <PanelRight/>Session inspector
        <button aria-label="Close inspector" onClick={close}><kbd>Esc</kbd><X/></button>
      </div>
      <section>
        <div className="section-title">
          <h1 title={s.location} className="clip">{repo(s)}</h1>
          <CopyButton text={s.session_id} label={s.session_id.replace(/^antigravity:/, '').slice(0, 8)}/>
        </div>
        <div className="identity"><Status session={s}/><Harness name={s.harness}/><Branch name={s.git_branch}/></div>
        <dl>
          <div><dt>Model</dt><dd>{s.model || '—'}</dd></div>
          <div><dt>Working directory</dt><dd>{s.cwd || '—'}</dd></div>
          {s.repo_root && s.repo_root !== s.cwd && <div><dt>Repo root</dt><dd>{s.repo_root}</dd></div>}
          <div><dt>Started</dt><dd>{timestamp(s.started_at)}</dd></div>
          <div><dt>Last event</dt><dd>{timestamp(s.last_event_at)}</dd></div>
          <div><dt>Last tool</dt><dd>{s.last_tool_name || '—'}</dd></div>
          <div><dt>Consecutive errors</dt><dd>{s.consecutive_errors}</dd></div>
        </dl>
      </section>
      <Breakdown session={s}/>
      <GitHandoff id={s.session_id}/>
    </div>
  </dialog>
}

function Reap({ process, live }: { process: Orphan, live: boolean }) {
  const [state, setState] = useState<'ready' | 'confirm' | 'pending' | 'done' | 'stale' | 'failed'>('ready')
  useEffect(() => {
    if (!live && state === 'confirm') return setState('ready')
    if (state === 'confirm') {
      const timer = setTimeout(() => setState('ready'), 6000)
      return () => clearTimeout(timer)
    }
  }, [state, live])

  async function reap() {
    if (state !== 'confirm') return setState('confirm')
    setState('pending')
    try {
      const response = await fetch('/api/reap/' + process.pid, {
        method: 'POST', headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ start_time_sec: process.start_time_sec }),
      })
      if (!response.ok && ![404, 409].includes(response.status)) throw new Error('Reap failed')
      const { outcome } = await response.json()
      setState(outcome === 'Terminated' ? 'done' : 'stale')
    } catch {
      setState('failed')
    }
  }

  return <div className="actions">
    <button className={'danger ' + state} disabled={!live || ['pending', 'done', 'stale'].includes(state)} onClick={reap} onKeyDown={e => { if (e.key === 'Escape') setState('ready') }}>
      { {ready: 'Reap', confirm: 'Confirm?', pending: 'Reaping…', done: 'Reaped', stale: 'Skipped', failed: 'Retry'}[state] }
    </button>
    {state === 'confirm' && <button aria-label="Cancel" onClick={() => setState('ready')}><X/></button>}
  </div>
}

function Orphans({ rows, live }: { rows: Orphan[], live: boolean }) {
  return <>
    <div className="toolbar"><h1>Orphans &amp; Ports</h1><span className="count">{rows.length}</span></div>
    {rows.length ? <div className="scroll"><table className="orphans">
      <thead><tr>
        <th>Process</th><th>PID</th><th>Listening</th><th className="right">RAM</th>
        <th className="right">CPU</th><th>Reason</th><th>Repo / cwd</th><th/>
      </tr></thead>
      <tbody>{rows.map(p => <tr key={p.pid + ':' + p.start_time_sec}>
        <td className="clip" title={p.cmdline}><i className="orphan"/>{p.name}</td>
        <td className="mono" title={'First seen ' + timestamp(p.first_seen_at)}>{p.pid}</td>
        <td><div className="ports">{p.bound_ports.map(port => <span className="tag" key={port}>:{port}</span>)}
          {!p.bound_ports.length && '—'}</div></td>
        <td className="num">{(p.memory_bytes / 1048576).toFixed(1)} MB</td>
        <td className="num">{p.cpu_pct.toFixed(1)}%</td>
        <td><span className="tag">{p.reason}</span></td>
        <td className="mono clip secondary" title={p.cwd || p.repo_root || ''}>{p.repo_root || p.cwd || '—'}</td>
        <td>{p.reason === 'wsl_ppid_1' ? <span className="secondary">Read-only</span> : <Reap process={p} live={live}/>}</td>
      </tr>)}</tbody>
    </table></div> : <div className="empty">
      <Network/>{live ? 'No stray agent or MCP processes detected — scanning every 5s' : 'Waiting for a live scan…'}
    </div>}
  </>
}

function Transcripts({ sessions, inspect }: { sessions: Session[], inspect: Inspect }) {
  const [query, setQuery] = useState('')
  const [results, setResults] = useState<Hit[]>([])
  const [message, setMessage] = useState('')
  useEffect(() => {
    const controller = new AbortController()
    setResults([])
    if (!query.trim()) return setMessage('')
    setMessage('Searching…')
    const timer = setTimeout(async () => {
      try {
        const hits = await get<Hit[]>('search?q=' + encodeURIComponent(query) + '&limit=50', controller.signal)
        if (controller.signal.aborted) return
        setResults(hits)
        setMessage(hits.length ? '' : 'No matching transcripts')
      } catch {
        if (!controller.signal.aborted) setMessage('Search failed. Try a shorter query or check the connection.')
      }
    }, 180)
    return () => { clearTimeout(timer); controller.abort() }
  }, [query])

  const byId = new Map(sessions.map(s => [s.session_id, s]))
  return <>
    <div className="toolbar">
      <label className="field command"><Search/>
        <input id="search" type="search" autoFocus maxLength={512} aria-label="Search local transcripts"
          placeholder="Search local transcripts..." value={query} onChange={e => setQuery(e.target.value)}/>
        <kbd>/</kbd>
      </label>
    </div>
    <div aria-live="polite">
      {!query.trim() && <div className="empty"><Search/>Search messages and tools across all sessions</div>}
      {message && <p className="message">{message}</p>}
      {results.map((hit, i) => {
        const session = byId.get(hit.session_id)
        return <button className="result" key={i} disabled={!session} onClick={() => inspect(hit.session_id)}>
          <span className="result-meta"><span className="tag">{hit.role}</span>
            {session && <Harness name={session.harness}/>}
            <strong className="clip">{session ? repo(session) : hit.session_id}</strong>
            <time>{timestamp(hit.recorded_at)}</time><ChevronRight className="chevron"/>
          </span>
          <span className="snippet">{hit.snippet.split(/\[([^\]]+)\]/g).map((text, j) =>
            j % 2 ? <mark key={j}>{text}</mark> : text)}</span>
        </button>
      })}
    </div>
  </>
}

function App() {
  const { data, live } = useSnapshot()
  const [view, setView] = useState<View>('Fleet')
  const [selected, inspect] = useState<string>()
  const session = data?.sessions.find(s => s.session_id === selected)
  function switchTo(next: View) {
    inspect(undefined)
    setView(next)
    if (next === 'Search') document.getElementById('search')?.focus()
  }
  useEffect(() => {
    function shortcut(e: KeyboardEvent) {
      if (e.ctrlKey || e.metaKey || e.altKey || e.isComposing || e.defaultPrevented) return
      if (e.target instanceof HTMLElement && (e.target.matches('input,textarea,select') || e.target.isContentEditable)) return
      const tab = tabs.find((_, index) => e.key === String(index + 1))
      if (!tab && e.key !== '/') return
      e.preventDefault()
      switchTo(tab?.name ?? 'Search')
    }
    window.addEventListener('keydown', shortcut)
    return () => window.removeEventListener('keydown', shortcut)
  }, [])
  return <>
    <header>
      <div className="bar">
        <div className="brand"><img src="/strayd.svg" width="22" height="22" alt=""/>strayd</div>
        <nav aria-label="Views">{tabs.map(({ name, icon: Icon }, i) => {
          const count = name === 'Fleet' ? data?.sessions.length : name === 'Orphans' ? data?.orphans.length : undefined
          return <button key={name} aria-current={view === name ? 'page' : undefined}
            aria-keyshortcuts={String(i + 1)} onClick={() => switchTo(name)}>
            <Icon/>{name}
            {count !== undefined && <span className={'count' + (name === 'Orphans' && count ? ' alarm' : '')}>{count}</span>}
            <kbd>{i + 1}</kbd>
          </button>
        })}</nav>
        <div className="connection">
          <span role="status" className={live ? 'working' : 'idle'}><i/>{live ? 'Live' : data ? 'Reconnecting' : 'Connecting'}</span>
          <code title="Local SQLite database"><Database/>{location.host}</code>
        </div>
      </div>
      <Overview data={data}/>
    </header>
    <main>
      {!live && <p className="message">{data ? 'Connection lost. Showing the last snapshot.' : 'Connecting to the local daemon…'}</p>}
      {view === 'Fleet' && data && <Fleet sessions={data.sessions} inspect={inspect}/>}
      {view === 'Orphans' && data && <Orphans rows={data.orphans} live={live}/>}
      {view === 'Search' && <Transcripts sessions={data?.sessions ?? []} inspect={inspect}/>}
    </main>
    <footer>
      <span><Monitor/>Local only</span>
      <span><kbd>1</kbd><kbd>2</kbd><kbd>3</kbd> Switch view</span>
      <span><kbd>/</kbd> Search</span>
      <span><kbd>Esc</kbd> Close inspector</span>
    </footer>
    {session && <Inspector key={session.session_id} session={session} close={() => inspect(undefined)}/>}
  </>
}

createRoot(document.getElementById('root')!).render(<App/>)
