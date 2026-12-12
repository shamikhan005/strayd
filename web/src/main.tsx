import { useEffect, useRef, useState } from 'react'
import { createRoot } from 'react-dom/client'
import {
  Activity, Check, CheckCircle2, ChevronDown, CircleDollarSign, Copy, GitBranch,
  Layers, ListFilter, Network, Search, SquareTerminal, Unplug, X,
} from 'lucide-react'
import { get, useSnapshot, type Hit, type Orphan, type Session, type Snapshot } from './api'
import './style.css'

const tabs = [
  { name: 'Fleet', icon: Layers },
  { name: 'Orphans & Ports', icon: Network },
  { name: 'Search', icon: Search },
]
const statuses = ['working', 'waiting', 'looping', 'idle']
const number = new Intl.NumberFormat('en-US')
const usd = (n: number) => n > 0 && n < 0.01 ? '<$0.01' : '$' + n.toLocaleString('en-US', { minimumFractionDigits: 2, maximumFractionDigits: 2 })

function timestamp(at: string) {
  return Number.isFinite(Date.parse(at)) ? new Date(at).toLocaleString() : '-'
}

function elapsed(at: string) {
  const seconds = Math.floor((Date.now() - Date.parse(at)) / 1000)
  if (!Number.isFinite(seconds)) return '-'
  if (seconds < 5) return 'Just now'
  if (seconds < 60) return seconds + 's ago'
  if (seconds < 3600) return Math.floor(seconds / 60) + 'm ago'
  if (seconds < 86400) return Math.floor(seconds / 3600) + 'h ago'
  return Math.floor(seconds / 86400) + 'd ago'
}

function Overview({ totals }: { totals?: Snapshot['totals'] }) {
  const badges = [
    ['working', 'Active', totals?.active],
    ['waiting', 'Waiting', totals?.waiting],
    ['looping', 'Looping', totals?.looping],
    ['orphan', 'Orphans', totals?.orphans],
  ] as const
  return <div className="overview">
    <div className="metric">
      <span><Activity size={16}/>Total tokens</span>
      <strong>{totals ? number.format(totals.total_tokens) : '-'}</strong>
    </div>
    <div className="metric">
      <span><CircleDollarSign size={16}/>Est. USD</span>
      <strong>{totals ? usd(totals.est_cost_usd) : '-'}</strong>
    </div>
    <div className="counts">
      {badges.map(([color, label, count]) =>
        <span key={label} className={color}><i/>{label}<b>{count ?? '-'}</b></span>
      )}
    </div>
  </div>
}

function Handoff({ id }: { id: string }) {
  const [state, setState] = useState<'ready' | 'loading' | 'copied' | 'failed'>('ready')
  const [preview, setPreview] = useState('')
  const dialog = useRef<HTMLDialogElement>(null)
  useEffect(() => {
    if (state === 'copied' || state === 'failed') {
      const timer = setTimeout(() => setState('ready'), 3000)
      return () => clearTimeout(timer)
    }
  }, [state])

  async function copy() {
    setState('loading')
    try {
      const { markdown } = await get<{ markdown: string }>('sessions/' + encodeURIComponent(id) + '/handoff')
      try {
        await navigator.clipboard.writeText(markdown)
        setState('copied')
      } catch {
        setPreview(markdown)
        dialog.current?.showModal()
        setState('ready')
      }
    } catch {
      setState('failed')
    }
  }

  return <>
    <button className="copy" onClick={copy} disabled={state === 'loading'}>
      {state === 'copied' ? <Check/> : <Copy/>}
      {{ready: 'Copy Handoff', loading: 'Preparing…', copied: 'Copied', failed: 'Retry copy'}[state]}
    </button>
    <dialog ref={dialog} aria-label="Session handoff">
      <div className="toolbar"><h2>Session handoff</h2>
        <button aria-label="Close" onClick={() => dialog.current?.close()}><X/></button>
      </div>
      <p>Clipboard unavailable. Select and copy the Markdown below.</p>
      <textarea readOnly value={preview} onFocus={e => e.target.select()}/>
    </dialog>
  </>
}

function Filter({ label, values, value, change }: {
  label: string, values: string[], value: string, change: (v: string) => void
}) {
  return <label className="filter">
    {label === 'statuses' ? <ListFilter/> : <SquareTerminal/>}
    <select aria-label={'Filter by ' + label} value={value} onChange={e => change(e.target.value)}>
      <option value="">All {label}</option>
      {values.map(v => <option key={v} value={v}>{v}</option>)}
    </select>
    <ChevronDown/>
  </label>
}

function Fleet({ sessions }: { sessions: Session[] }) {
  const [status, setStatus] = useState('')
  const [harness, setHarness] = useState('')
  const [limit, setLimit] = useState(50)
  const harnesses = [...new Set(sessions.map(s => s.harness))].sort()
  const rows = sessions.filter(s => (!status || s.status === status) && (!harness || s.harness === harness))

  return <>
    <div className="toolbar">
      <h1>Sessions <small>{rows.length}</small></h1>
      <div className="filters">
        <Filter label="statuses" values={statuses} value={status} change={setStatus}/>
        <Filter label="harnesses" values={harnesses} value={harness} change={setHarness}/>
      </div>
    </div>
    {rows.length ? <div className="panel">
      <table>
        <thead><tr>
          <th>Status</th><th>Harness</th><th>Repo / branch</th><th>Model</th>
          <th className="num">Tokens</th><th className="num">Est. USD</th><th>Last activity</th><th/>
        </tr></thead>
        <tbody>{rows.slice(0, limit).map(s => <tr key={s.session_id}>
          <td><span className={'pill ' + s.status} title={s.consecutive_errors + ' consecutive errors'}><i/>{s.status}</span></td>
          <td className="harness" title={s.session_id}>{s.harness}</td>
          <td title={s.location || s.session_id}>
            <strong className="truncate">{s.location.split(/[\\/]/).filter(Boolean).pop() || s.session_id}</strong>
            <div className="branch"><GitBranch size={13}/><span className="truncate" title={s.git_branch ?? ''}>{s.git_branch || '-'}</span></div>
          </td>
          <td><span className="model truncate" title={s.model}>{s.model || '-'}</span></td>
          <td className="num" data-label="Tokens">{number.format(s.total_tokens)}</td>
          <td className="num" data-label="Est. USD" title={s.priced ? '$' + s.est_cost_usd.toFixed(6) : 'Unpriced model'}>{s.priced ? usd(s.est_cost_usd) : '-'}</td>
          <td className="muted" title={timestamp(s.last_event_at)}>{elapsed(s.last_event_at)}</td>
          <td><Handoff id={s.session_id}/></td>
        </tr>)}</tbody>
      </table>
      {limit < rows.length && <button className="more" onClick={() => setLimit(limit + 50)}>Show more <ChevronDown/></button>}
    </div> : <div className="empty panel">
      <Layers/><h2>{sessions.length ? 'No matching sessions' : 'No sessions yet'}</h2>
      {sessions.length ? <button onClick={() => {setStatus(''); setHarness('')}}>Clear filters</button>
        : <p>Claude and Codex sessions will appear here as local logs arrive.</p>}
    </div>}
  </>
}

function Reap({ process, live }: { process: Orphan, live: boolean }) {
  const [state, setState] = useState<'ready' | 'confirm' | 'pending' | 'done' | 'stale' | 'failed'>('ready')
  useEffect(() => {
    if (state === 'confirm') {
      const timer = setTimeout(() => setState('ready'), 6000)
      return () => clearTimeout(timer)
    }
  }, [state])

  async function reap() {
    if (state !== 'confirm') return setState('confirm')
    setState('pending')
    try {
      const response = await fetch('/api/reap/' + process.pid, {
        method: 'POST', headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ start_time_sec: process.start_time_sec }),
      })
      const { outcome } = await response.json()
      setState(outcome === 'Terminated' ? 'done' : 'stale')
    } catch {
      setState('failed')
    }
  }

  return <div className="actions">
    <button className={'danger ' + state} disabled={!live || ['pending', 'done', 'stale'].includes(state)} onClick={reap}>
      <Unplug/>{ {ready: 'Reap', confirm: 'Confirm ' + process.pid, pending: 'Reaping…', done: 'Reaped', stale: 'Skipped', failed: 'Retry'}[state] }
    </button>
    {state === 'confirm' && <button aria-label="Cancel" onClick={() => setState('ready')}><X/></button>}
  </div>
}

function Orphans({ rows, live }: { rows: Orphan[], live: boolean }) {
  return <>
    <div className="toolbar"><h1>Orphans &amp; Ports <small>{rows.length}</small></h1></div>
    {rows.length ? <div className="panel"><table>
      <thead><tr>
        <th>Process</th><th>PID</th><th className="num">RAM</th><th className="num">CPU</th>
        <th>TCP ports</th><th>Reason</th><th>Repo / cwd</th><th/>
      </tr></thead>
      <tbody>{rows.map(p => <tr key={p.pid + ':' + p.start_time_sec}>
        <td title={p.cmdline}><strong className="truncate">{p.name}</strong></td>
        <td className="mono" data-label="PID" title={'First seen ' + timestamp(p.first_seen_at)}>{p.pid}</td>
        <td className="num" data-label="RAM">{(p.memory_bytes / 1048576).toFixed(1)} MB</td>
        <td className="num" data-label="CPU">{p.cpu_pct.toFixed(1)}%</td>
        <td className="ports" data-label="TCP ports">{p.bound_ports.join(', ') || '-'}</td>
        <td>{p.reason.replaceAll('_', ' ')}</td>
        <td><span className="truncate muted" title={p.repo_root || p.cwd || ''}>{p.repo_root || p.cwd || '-'}</span></td>
        <td><Reap process={p} live={live}/></td>
      </tr>)}</tbody>
    </table></div> : <div className="empty panel"><CheckCircle2/><h2>No orphan processes</h2><p>Monitoring local processes and TCP ports.</p></div>}
  </>
}

function Transcripts() {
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

  return <>
    <div className="toolbar"><h1>Search transcripts</h1></div>
    <label className="search"><Search/><input type="search" autoFocus maxLength={512} aria-label="Search local transcripts" placeholder="Search local transcripts…" value={query} onChange={e => setQuery(e.target.value)}/></label>
    <div aria-live="polite">
      {message && <p className="message">{message}</p>}
      {results.map((hit, i) => <article key={i}>
        <div><strong>{hit.role}</strong><code>{hit.session_id}</code><time>{timestamp(hit.recorded_at)}</time></div>
        <p>{hit.snippet.split(/\[([^\]]+)\]/g).map((text, j) => j % 2 ? <mark key={j}>{text}</mark> : text)}</p>
      </article>)}
    </div>
  </>
}

function App() {
  const { data, live } = useSnapshot()
  const [view, setView] = useState('Fleet')
  return <>
    <header>
      <div className="bar"><div className="wrap">
        <div className="brand"><img src="/strayd.svg" width="30" height="30" alt=""/>strayd</div>
        <nav>{tabs.map(({ name, icon: Icon }) =>
          <button key={name} aria-current={view === name ? 'page' : undefined} onClick={() => setView(name)}>
            <Icon/>{name}
          </button>
        )}</nav>
        <span role="status" className={'connection ' + (live ? 'working' : 'waiting')}><i/>{live ? 'Live' : data ? 'Reconnecting' : 'Connecting'}</span>
      </div></div>
      <div className="wrap"><Overview totals={data?.totals}/></div>
    </header>
    <main className="wrap">
      {!live && <p className="message">{data ? 'Connection lost. Showing the last snapshot.' : 'Connecting to the local daemon…'}</p>}
      {view === 'Fleet' && data && <Fleet sessions={data.sessions}/>}
      {view === 'Orphans & Ports' && data && <Orphans rows={data.orphans} live={live}/>}
      {view === 'Search' && <Transcripts/>}
    </main>
  </>
}

createRoot(document.getElementById('root')!).render(<App/>)
