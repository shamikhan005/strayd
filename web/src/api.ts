import { useEffect, useState } from 'react'

export interface Session {
  session_id: string
  harness: string
  location: string
  cwd: string
  repo_root: string | null
  git_branch: string | null
  model: string
  status: string
  started_at: string
  last_event_at: string
  last_tool_name: string | null
  input_tokens: number
  output_tokens: number
  cache_read_tokens: number
  cache_creation_tokens: number
  total_tokens: number
  est_cost_usd: number
  priced: boolean
  consecutive_errors: number
}

export interface Handoff {
  markdown: string
  git_status: string
  commits: string
  diff_stat: string
  unavailable: string[]
}

export interface Orphan {
  pid: number
  start_time_sec: number
  name: string
  cmdline: string
  cwd: string | null
  repo_root: string | null
  bound_ports: number[]
  memory_bytes: number
  cpu_pct: number
  reason: string
  first_seen_at: string
}

export interface Hit {
  session_id: string
  recorded_at: string
  role: string
  snippet: string
}

export interface Snapshot {
  sessions: Session[]
  orphans: Orphan[]
  totals: {
    total_tokens: number
    est_cost_usd: number
    active: number
    waiting: number
    looping: number
    orphans: number
  }
}

export async function get<T>(path: string, signal?: AbortSignal): Promise<T> {
  const response = await fetch('/api/' + path, { signal })
  if (!response.ok) throw new Error('Request failed')
  return response.json()
}

export function useSnapshot() {
  const [data, setData] = useState<Snapshot>()
  const [live, setLive] = useState(false)
  useEffect(() => {
    let socket: WebSocket
    let retry: number
    let disposed = false

    function connect() {
      socket = new WebSocket('ws://' + location.host + '/ws')
      socket.onmessage = event => {
        setData(JSON.parse(event.data))
        setLive(true)
      }
      socket.onclose = () => {
        setLive(false)
        if (!disposed) retry = window.setTimeout(connect, 2000)
      }
    }
    connect()
    return () => {
      disposed = true
      window.clearTimeout(retry)
      socket.close()
    }
  }, [])
  return { data, live }
}
