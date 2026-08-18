export interface WorkspaceSummary {
  name: string;
  status: string;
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

export interface ConsoleBackend {
  list(): Promise<WorkspaceSummary[]>;
  status(name: string): Promise<WorkspaceDetail>;
  start(name: string): Promise<WorkspaceDetail>;
  stop(name: string): Promise<WorkspaceDetail>;
  checkpoint(name: string, label: string): Promise<{ hash: string; label: string }>;
  rollback(name: string, target: string): Promise<{ hash: string; target: string }>;
  snapshots(name: string): Promise<SnapshotEntry[]>;
  listFs(name: string, relPath: string): Promise<FsEntry[]>;
  readFile(name: string, relPath: string): Promise<FileContent>;
  writeFile(name: string, relPath: string, content: string): Promise<{ path: string }>;
  searchFs(name: string, query: string): Promise<FsEntry[]>;
  branches(name: string): Promise<BranchInfo[]>;
  branchCreate(name: string, branch: string, from?: string): Promise<{ branch_id?: number }>;
  branchDelete(name: string, branch: string): Promise<void>;
  branchMerge(
    name: string,
    source: string,
    into: string,
    label?: string,
  ): Promise<{ commit?: string; conflicts?: string[] }>;
  daemonInfo(name: string): Promise<DaemonInfo>;
  memoryStats(name: string): Promise<MemoryStats>;
  telemetry(name: string): Promise<TelemetryStatus>;
  gc(
    name: string,
    opts: { dryRun: boolean; keepLast?: number; keepLabels?: string[] },
  ): Promise<GcResult>;
}
