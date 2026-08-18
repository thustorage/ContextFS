export type WorkspaceStatus = "started" | "stale" | "stopped" | string;

export interface WorkspaceSummary {
  name: string;
  status: WorkspaceStatus;
  mount: string;
}

export interface WorkspaceDetail extends WorkspaceSummary {
  socket?: string;
  store?: string;
  telemetry?: string;
  fields: Record<string, string>;
}

export interface SnapshotEntry {
  label: string;
  hash: string;
  at: string;
}

export interface FsEntry {
  name: string;
  path: string;
  type: "file" | "dir";
  size?: number;
  mtime?: string;
}

export interface FileContent {
  path: string;
  content: string;
  encoding: "utf8" | "base64";
  binary: boolean;
  mime: string;
}

export interface BranchInfo {
  name: string;
  branch_id: number;
  commit: string;
}

export interface MemoryStats {
  ok?: boolean;
  daemon_rss_kb?: number;
  rss_kb?: number;
  write_buffers?: { count: number; dirty_bytes: number };
  branches?: Array<{
    name: string;
    base_entries: number;
    base_shared_by: number;
    delta_entries: number;
    delta_tombstones: number;
  }>;
}

export interface TelemetryStatus {
  backends: Array<{
    name: string;
    supported_ops?: number;
    pre_op_verdicts?: boolean;
    started?: boolean;
    status?: string;
  }>;
}

export interface DaemonInfo {
  ok?: boolean;
  version?: string;
  branch?: string;
  commit?: string;
  telemetry_drops_total?: number;
  session_active?: boolean;
  policy_version?: number;
  bootstrap_pending?: boolean;
  ebpf_available?: boolean;
}

export interface GcResult {
  ok: boolean;
  error?: string;
  dry_run?: boolean;
  roots?: { branches: number; state_refs: number; runtime_states: number };
  marked_objects?: number;
  marked_bytes?: number;
  swept_objects?: number;
  swept_bytes?: number;
  sweep_errors?: number;
  compacted_commits?: number;
  missing_objects?: number;
  duration_ms?: number;
}

export interface MergeResult {
  commit?: string;
  conflicts?: string[];
}

export interface ApiErrorBody {
  error: string;
}

async function request<T>(path: string, init?: RequestInit): Promise<T> {
  const res = await fetch(path, {
    ...init,
    headers: {
      "Content-Type": "application/json",
      ...(init?.headers ?? {}),
    },
  });
  const data = await res.json().catch(() => ({}));
  if (!res.ok) {
    const msg = (data as ApiErrorBody).error || res.statusText || "request failed";
    throw new Error(msg);
  }
  return data as T;
}

function ws(name: string, suffix: string) {
  return `/api/workspaces/${encodeURIComponent(name)}${suffix}`;
}

export const api = {
  workspaces: () => request<WorkspaceSummary[]>("/api/workspaces"),
  workspace: (name: string) => request<WorkspaceDetail>(ws(name, "")),
  start: (name: string) =>
    request<WorkspaceDetail>(ws(name, "/start"), { method: "POST" }),
  stop: (name: string) =>
    request<WorkspaceDetail>(ws(name, "/stop"), { method: "POST" }),
  checkpoint: (name: string, label: string) =>
    request<{ hash: string; label: string }>(ws(name, "/checkpoint"), {
      method: "POST",
      body: JSON.stringify({ label }),
    }),
  rollback: (name: string, target: string) =>
    request<{ hash: string; target: string }>(ws(name, "/rollback"), {
      method: "POST",
      body: JSON.stringify({ target }),
    }),
  snapshots: (name: string) => request<SnapshotEntry[]>(ws(name, "/snapshots")),
  fs: (name: string, path = ".") =>
    request<FsEntry[]>(`${ws(name, "/fs")}?path=${encodeURIComponent(path)}`),
  file: (name: string, path: string) =>
    request<FileContent>(`${ws(name, "/file")}?path=${encodeURIComponent(path)}`),
  writeFile: (name: string, path: string, content: string) =>
    request<{ path: string }>(ws(name, "/file"), {
      method: "PUT",
      body: JSON.stringify({ path, content }),
    }),
  search: (name: string, q: string) =>
    request<FsEntry[]>(`${ws(name, "/search")}?q=${encodeURIComponent(q)}`),
  branches: (name: string) => request<BranchInfo[]>(ws(name, "/branches")),
  branchCreate: (name: string, branch: string, from?: string) =>
    request<{ branch_id?: number }>(ws(name, "/branches"), {
      method: "POST",
      body: JSON.stringify({ name: branch, from }),
    }),
  branchDelete: (name: string, branch: string) =>
    request<{ ok: boolean }>(
      `${ws(name, "/branches")}/${encodeURIComponent(branch)}`,
      { method: "DELETE" },
    ),
  branchMerge: (name: string, source: string, into: string, label?: string) =>
    request<MergeResult>(ws(name, "/branches/merge"), {
      method: "POST",
      body: JSON.stringify({ source, into, label }),
    }),
  daemon: (name: string) => request<DaemonInfo>(ws(name, "/daemon")),
  memory: (name: string) => request<MemoryStats>(ws(name, "/memory")),
  telemetry: (name: string) => request<TelemetryStatus>(ws(name, "/telemetry")),
  gc: (
    name: string,
    opts: { dryRun: boolean; keepLast?: number; keepLabels?: string[] },
  ) => request<GcResult>(ws(name, "/gc"), { method: "POST", body: JSON.stringify(opts) }),
  meta: () => request<{ mock: boolean; root: string; bin: string; ctl?: string }>("/api/meta"),
};
