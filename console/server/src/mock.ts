import fs from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import {
  appendHistory,
  guessMime,
  isProbablyText,
  resolveUnderMount,
} from "./cli.js";
import type {
  BranchInfo,
  ConsoleBackend,
  DaemonInfo,
  FileContent,
  FsEntry,
  GcResult,
  MemoryStats,
  SnapshotEntry,
  TelemetryStatus,
  WorkspaceDetail,
  WorkspaceSummary,
} from "./types.js";

const TINY_PNG = Buffer.from(
  "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==",
  "base64",
);

interface MockWs {
  name: string;
  status: string;
  mount: string;
  socket: string;
  store: string;
  telemetry: string;
  head: string;
  currentBranch: string;
  snapshots: SnapshotEntry[];
  branches: BranchInfo[];
  nextBranchId: number;
}

function mockHash(seed: string): string {
  const hex = Buffer.from(seed).toString("hex").padEnd(64, "0");
  return hex.slice(0, 64);
}

function detail(ws: MockWs): WorkspaceDetail {
  const fields: Record<string, string> = {
    name: ws.name,
    mount: ws.mount,
    socket: ws.socket,
    store: ws.store,
    telemetry: ws.telemetry,
    status: ws.status,
    head: ws.head,
    branch: ws.currentBranch,
  };
  return {
    name: ws.name,
    status: ws.status,
    mount: ws.mount,
    socket: ws.socket,
    store: ws.store,
    telemetry: ws.telemetry,
    fields,
  };
}

export class MockBackend implements ConsoleBackend {
  private workspaces = new Map<string, MockWs>();
  private base: string;

  constructor() {
    this.base = path.join(os.tmpdir(), "agentvfs-console-mock");
  }

  async init(): Promise<void> {
    await fs.mkdir(this.base, { recursive: true });
    await this.ensureDemo("demo");
    await this.ensureDemo("my-task");
    const stopped = this.workspaces.get("my-task");
    if (stopped) stopped.status = "stopped";
  }

  private async ensureDemo(name: string): Promise<void> {
    const mount = path.join(this.base, name, "mount");
    await fs.mkdir(path.join(mount, "src"), { recursive: true });
    await fs.writeFile(
      path.join(mount, "README.md"),
      `# ${name}\n\nMock AgentVFS workspace for console UI.\n`,
    );
    await fs.writeFile(
      path.join(mount, "src", "main.ts"),
      `export function hello() {\n  return "agentvfs";\n}\n`,
    );
    await fs.writeFile(path.join(mount, "logo.png"), TINY_PNG);
    const head = mockHash(`mock:${name}:initial`);
    this.workspaces.set(name, {
      name,
      status: "started",
      mount,
      socket: path.join(this.base, name, "control.sock"),
      store: path.join(this.base, name, "store"),
      telemetry: "none",
      head,
      currentBranch: "main",
      snapshots: [
        {
          label: "initial",
          hash: head,
          at: new Date().toISOString(),
        },
      ],
      branches: [
        { name: "main", branch_id: 0, commit: head },
        { name: "experiment", branch_id: 1, commit: head },
      ],
      nextBranchId: 2,
    });
  }

  private get(name: string): MockWs {
    const ws = this.workspaces.get(name);
    if (!ws) throw new Error(`unknown workspace: ${name}`);
    return ws;
  }

  private requireLive(name: string): MockWs {
    const ws = this.get(name);
    if (ws.status !== "started") throw new Error("workspace is not running");
    return ws;
  }

  async list(): Promise<WorkspaceSummary[]> {
    return [...this.workspaces.values()].map((w) => ({
      name: w.name,
      status: w.status,
      mount: w.mount,
    }));
  }

  async status(name: string): Promise<WorkspaceDetail> {
    return detail(this.get(name));
  }

  async start(name: string): Promise<WorkspaceDetail> {
    const ws = this.get(name);
    ws.status = "started";
    return detail(ws);
  }

  async stop(name: string): Promise<WorkspaceDetail> {
    const ws = this.get(name);
    ws.status = "stopped";
    return detail(ws);
  }

  async checkpoint(name: string, label: string): Promise<{ hash: string; label: string }> {
    const ws = this.get(name);
    const hash = mockHash(`${name}:${label}:${Date.now()}`);
    const at = new Date().toISOString();
    ws.head = hash;
    const br = ws.branches.find((b) => b.name === ws.currentBranch);
    if (br) br.commit = hash;
    ws.snapshots.unshift({ label, hash, at });
    await appendHistory(name, { label, hash, at });
    return { hash, label };
  }

  async rollback(name: string, target: string): Promise<{ hash: string; target: string }> {
    const ws = this.requireLive(name);
    const hit =
      ws.snapshots.find((s) => s.hash === target || s.label === target) ?? null;
    const hash = hit?.hash ?? target;
    ws.head = hash;
    const br = ws.branches.find((b) => b.name === ws.currentBranch);
    if (br) br.commit = hash;
    const readme = path.join(ws.mount, "README.md");
    await fs.appendFile(
      readme,
      `\n<!-- rolled back to ${target} at ${new Date().toISOString()} -->\n`,
    );
    return { hash, target };
  }

  async snapshots(name: string): Promise<SnapshotEntry[]> {
    return this.get(name).snapshots;
  }

  async listFs(name: string, relPath: string): Promise<FsEntry[]> {
    const ws = this.requireLive(name);
    const abs = resolveUnderMount(ws.mount, relPath);
    const entries = await fs.readdir(abs, { withFileTypes: true });
    const out: FsEntry[] = [];
    for (const ent of entries) {
      const childAbs = path.join(abs, ent.name);
      const rel = path.relative(ws.mount, childAbs).split(path.sep).join("/");
      const st = await fs.stat(childAbs);
      out.push({
        name: ent.name,
        path: rel || ".",
        type: ent.isDirectory() ? "dir" : "file",
        size: st.size,
        mtime: st.mtime.toISOString(),
      });
    }
    out.sort((a, b) => {
      if (a.type !== b.type) return a.type === "dir" ? -1 : 1;
      return a.name.localeCompare(b.name);
    });
    return out;
  }

  async readFile(name: string, relPath: string): Promise<FileContent> {
    const ws = this.get(name);
    const abs = resolveUnderMount(ws.mount, relPath);
    const st = await fs.stat(abs);
    if (!st.isFile()) throw new Error("not a file");
    if (st.size > 2_000_000) throw new Error("file larger than 2MB");
    const buf = await fs.readFile(abs);
    const mime = guessMime(relPath);
    const image = mime.startsWith("image/");
    if (image || !isProbablyText(buf)) {
      return {
        path: relPath,
        content: buf.toString("base64"),
        encoding: "base64",
        binary: true,
        mime,
      };
    }
    return {
      path: relPath,
      content: buf.toString("utf8"),
      encoding: "utf8",
      binary: false,
      mime: mime === "application/octet-stream" ? "text/plain" : mime,
    };
  }

  async writeFile(name: string, relPath: string, content: string): Promise<{ path: string }> {
    const ws = this.requireLive(name);
    const abs = resolveUnderMount(ws.mount, relPath);
    await fs.mkdir(path.dirname(abs), { recursive: true });
    await fs.writeFile(abs, content, "utf8");
    return { path: relPath };
  }

  async searchFs(name: string, query: string): Promise<FsEntry[]> {
    const q = query.trim().toLowerCase();
    if (!q) return [];
    const ws = this.requireLive(name);
    const hits: FsEntry[] = [];
    const walk = async (dir: string, depth: number) => {
      if (hits.length >= 200 || depth > 8) return;
      let entries;
      try {
        entries = await fs.readdir(dir, { withFileTypes: true });
      } catch {
        return;
      }
      for (const ent of entries) {
        if (hits.length >= 200) return;
        const childAbs = path.join(dir, ent.name);
        const rel = path.relative(ws.mount, childAbs).split(path.sep).join("/");
        if (ent.name.toLowerCase().includes(q) || rel.toLowerCase().includes(q)) {
          const st = await fs.stat(childAbs);
          hits.push({
            name: ent.name,
            path: rel || ".",
            type: ent.isDirectory() ? "dir" : "file",
            size: st.size,
            mtime: st.mtime.toISOString(),
          });
        }
        if (ent.isDirectory()) await walk(childAbs, depth + 1);
      }
    };
    await walk(ws.mount, 0);
    return hits;
  }

  async branches(name: string): Promise<BranchInfo[]> {
    return this.requireLive(name).branches.map((b) => ({ ...b }));
  }

  async branchCreate(
    name: string,
    branch: string,
    from?: string,
  ): Promise<{ branch_id?: number }> {
    const ws = this.requireLive(name);
    if (!branch.trim()) throw new Error("branch name required");
    if (ws.branches.some((b) => b.name === branch)) {
      throw new Error(`branch already exists: ${branch}`);
    }
    const srcName = from || ws.currentBranch;
    const src = ws.branches.find((b) => b.name === srcName);
    if (!src) throw new Error(`unknown source branch: ${srcName}`);
    const branch_id = ws.nextBranchId++;
    ws.branches.push({ name: branch, branch_id, commit: src.commit });
    return { branch_id };
  }

  async branchDelete(name: string, branch: string): Promise<void> {
    const ws = this.requireLive(name);
    if (branch === "main") throw new Error("cannot delete main");
    if (branch === ws.currentBranch) throw new Error("cannot delete the current branch");
    const i = ws.branches.findIndex((b) => b.name === branch);
    if (i < 0) throw new Error(`unknown branch: ${branch}`);
    ws.branches.splice(i, 1);
  }

  async branchMerge(
    name: string,
    source: string,
    into: string,
    _label?: string,
  ): Promise<{ commit?: string; conflicts?: string[] }> {
    const ws = this.requireLive(name);
    if (source === into) throw new Error("cannot merge a branch into itself");
    const src = ws.branches.find((b) => b.name === source);
    const dst = ws.branches.find((b) => b.name === into);
    if (!src) throw new Error(`unknown source branch: ${source}`);
    if (!dst) throw new Error(`unknown target branch: ${into}`);
    if (source === "conflict") {
      return { conflicts: ["README.md", "src/main.ts"] };
    }
    const commit = mockHash(`${name}:merge:${source}:${into}:${Date.now()}`);
    dst.commit = commit;
    if (into === ws.currentBranch) ws.head = commit;
    return { commit };
  }

  async daemonInfo(name: string): Promise<DaemonInfo> {
    const ws = this.requireLive(name);
    return {
      ok: true,
      version: "mock",
      branch: ws.currentBranch,
      commit: ws.head,
      telemetry_drops_total: 0,
      session_active: true,
      policy_version: 1,
      bootstrap_pending: false,
      ebpf_available: false,
    };
  }

  async memoryStats(name: string): Promise<MemoryStats> {
    const ws = this.requireLive(name);
    return {
      ok: true,
      rss_kb: 12_288,
      write_buffers: { count: 2, dirty_bytes: 4096 },
      branches: ws.branches.map((b) => ({
        name: b.name,
        base_entries: 12,
        base_shared_by: b.name === "main" ? ws.branches.length : 1,
        delta_entries: b.name === ws.currentBranch ? 3 : 0,
        delta_tombstones: 0,
      })),
    };
  }

  async telemetry(_name: string): Promise<TelemetryStatus> {
    this.requireLive(_name);
    return { backends: [] };
  }

  async gc(
    name: string,
    opts: { dryRun: boolean; keepLast?: number; keepLabels?: string[] },
  ): Promise<GcResult> {
    this.requireLive(name);
    return {
      ok: true,
      dry_run: opts.dryRun,
      roots: { branches: 2, state_refs: 0, runtime_states: 0 },
      marked_objects: 18,
      marked_bytes: 48_000,
      swept_objects: opts.dryRun ? 0 : 5,
      swept_bytes: opts.dryRun ? 0 : 12_288,
      sweep_errors: 0,
      compacted_commits: opts.dryRun ? 0 : 1,
      missing_objects: 0,
      duration_ms: opts.dryRun ? 4 : 18,
    };
  }
}
