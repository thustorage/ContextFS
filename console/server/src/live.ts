import fs from "node:fs/promises";
import path from "node:path";
import {
  appendHistory,
  defaultWorkspaceRoot,
  guessMime,
  isProbablyText,
  parseKeyValue,
  parseListTsv,
  parseLogTsv,
  readHistory,
  resolveUnderMount,
  runAgentvfs,
  runAgentvfsCtl,
  runCtlJson,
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

function rootArgs(): string[] {
  return ["--root", defaultWorkspaceRoot()];
}

export class LiveBackend implements ConsoleBackend {
  async list(): Promise<WorkspaceSummary[]> {
    const r = await runAgentvfs(["workspace", "list", ...rootArgs()]);
    if (r.code !== 0) {
      throw new Error(r.stderr.trim() || "workspace list failed");
    }
    return parseListTsv(r.stdout);
  }

  async status(name: string): Promise<WorkspaceDetail> {
    const r = await runAgentvfs(["workspace", "status", name, ...rootArgs()]);
    const fields = parseKeyValue(r.stdout);
    if (!fields.name) fields.name = name;
    if (!fields.status && r.code !== 0) {
      throw new Error(r.stderr.trim() || "workspace status failed");
    }
    if (fields.status === "started" && fields.socket) {
      try {
        const info = await runCtlJson(fields.socket, ["status"]);
        if (typeof info.branch === "string") fields.branch = info.branch;
        if (typeof info.commit === "string") fields.commit = info.commit;
        if (typeof info.ebpf_available === "boolean") {
          fields.ebpf_available = String(info.ebpf_available);
        }
      } catch {
        /* ctl optional */
      }
    }
    return {
      name: fields.name || name,
      status: fields.status || "unknown",
      mount: fields.mount || "",
      socket: fields.socket,
      store: fields.store,
      telemetry: fields.telemetry,
      fields,
    };
  }

  async start(name: string): Promise<WorkspaceDetail> {
    const r = await runAgentvfs(["workspace", "start", name, ...rootArgs()]);
    if (r.code !== 0) {
      throw new Error(r.stderr.trim() || "workspace start failed");
    }
    return this.status(name);
  }

  async stop(name: string): Promise<WorkspaceDetail> {
    const r = await runAgentvfs(["workspace", "stop", name, ...rootArgs()]);
    if (r.code !== 0) {
      throw new Error(r.stderr.trim() || "workspace stop failed");
    }
    const fields = parseKeyValue(r.stdout);
    return {
      name: fields.name || name,
      status: fields.status || "stopped",
      mount: fields.mount || "",
      socket: fields.socket,
      store: fields.store,
      telemetry: fields.telemetry,
      fields,
    };
  }

  async checkpoint(name: string, label: string): Promise<{ hash: string; label: string }> {
    const r = await runAgentvfs([
      "workspace",
      "checkpoint",
      name,
      label,
      ...rootArgs(),
    ]);
    if (r.code !== 0) {
      throw new Error(r.stderr.trim() || "checkpoint failed");
    }
    const hash = r.stdout.trim().split(/\r?\n/)[0]?.trim() || "";
    if (!hash) throw new Error("checkpoint returned empty hash");
    await appendHistory(name, {
      label,
      hash,
      at: new Date().toISOString(),
    });
    return { hash, label };
  }

  async rollback(name: string, target: string): Promise<{ hash: string; target: string }> {
    const r = await runAgentvfs([
      "workspace",
      "rollback",
      name,
      target,
      ...rootArgs(),
    ]);
    if (r.code !== 0) {
      throw new Error(r.stderr.trim() || "rollback failed");
    }
    const hash = r.stdout.trim().split(/\r?\n/)[0]?.trim() || target;
    return { hash, target };
  }

  async snapshots(name: string): Promise<SnapshotEntry[]> {
    const r = await runAgentvfs(["workspace", "log", name, ...rootArgs()]);
    if (r.code === 0) return parseLogTsv(r.stdout);
    if (r.code === 2) return readHistory(name);
    throw new Error(r.stderr.trim() || "workspace log failed");
  }

  private async requireLive(name: string): Promise<WorkspaceDetail> {
    const st = await this.status(name);
    if (st.status !== "started") throw new Error("workspace is not running");
    if (!st.socket) throw new Error("workspace has no control socket");
    if (!st.mount) throw new Error("workspace has no mount path");
    return st;
  }

  private async mountOf(name: string): Promise<string> {
    const st = await this.status(name);
    if (!st.mount) throw new Error("workspace has no mount path");
    return st.mount;
  }

  async listFs(name: string, relPath: string): Promise<FsEntry[]> {
    const mount = await this.mountOf(name);
    const abs = resolveUnderMount(mount, relPath);
    const entries = await fs.readdir(abs, { withFileTypes: true });
    const out: FsEntry[] = [];
    for (const ent of entries) {
      const childAbs = path.join(abs, ent.name);
      const rel = path.relative(mount, childAbs).split(path.sep).join("/");
      let size: number | undefined;
      let mtime: string | undefined;
      try {
        const st = await fs.stat(childAbs);
        size = st.size;
        mtime = st.mtime.toISOString();
      } catch {
        /* ignore */
      }
      out.push({
        name: ent.name,
        path: rel || ".",
        type: ent.isDirectory() ? "dir" : "file",
        size,
        mtime,
      });
    }
    out.sort((a, b) => {
      if (a.type !== b.type) return a.type === "dir" ? -1 : 1;
      return a.name.localeCompare(b.name);
    });
    return out;
  }

  async readFile(name: string, relPath: string): Promise<FileContent> {
    const mount = await this.mountOf(name);
    const abs = resolveUnderMount(mount, relPath);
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
    const st = await this.requireLive(name);
    const abs = resolveUnderMount(st.mount, relPath);
    const parent = path.dirname(abs);
    await fs.mkdir(parent, { recursive: true });
    await fs.writeFile(abs, content, "utf8");
    return { path: relPath };
  }

  async searchFs(name: string, query: string): Promise<FsEntry[]> {
    const q = query.trim().toLowerCase();
    if (!q) return [];
    const mount = await this.mountOf(name);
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
        const rel = path.relative(mount, childAbs).split(path.sep).join("/");
        if (ent.name.toLowerCase().includes(q) || rel.toLowerCase().includes(q)) {
          let size: number | undefined;
          let mtime: string | undefined;
          try {
            const st = await fs.stat(childAbs);
            size = st.size;
            mtime = st.mtime.toISOString();
          } catch {
            /* ignore */
          }
          hits.push({
            name: ent.name,
            path: rel || ".",
            type: ent.isDirectory() ? "dir" : "file",
            size,
            mtime,
          });
        }
        if (ent.isDirectory()) await walk(childAbs, depth + 1);
      }
    };
    await walk(mount, 0);
    return hits;
  }

  async branches(name: string): Promise<BranchInfo[]> {
    const st = await this.requireLive(name);
    const json = await runCtlJson(st.socket!, ["branch", "list"]);
    const list = Array.isArray(json.branches) ? json.branches : [];
    return list.map((b) => {
      const row = b as Record<string, unknown>;
      return {
        name: String(row.name || ""),
        branch_id: Number(row.branch_id || 0),
        commit: String(row.commit || ""),
      };
    });
  }

  async branchCreate(
    name: string,
    branch: string,
    from?: string,
  ): Promise<{ branch_id?: number }> {
    const st = await this.requireLive(name);
    const args = ["branch", "create", branch];
    if (from) args.push("--from", from);
    const json = await runCtlJson(st.socket!, args);
    return { branch_id: Number(json.branch_id || 0) };
  }

  async branchDelete(name: string, branch: string): Promise<void> {
    const st = await this.requireLive(name);
    await runCtlJson(st.socket!, ["branch", "delete", branch]);
  }

  async branchMerge(
    name: string,
    source: string,
    into: string,
    label?: string,
  ): Promise<{ commit?: string; conflicts?: string[] }> {
    const st = await this.requireLive(name);
    const args = ["branch", "merge", source, "--into", into];
    if (label) args.push("--label", label);
    const r = await runAgentvfsCtl(["--json", "--sock", st.socket!, ...args]);
    const text = r.stdout.trim() || r.stderr.trim();
    let parsed: Record<string, unknown> = {};
    try {
      parsed = text ? (JSON.parse(text) as Record<string, unknown>) : {};
    } catch {
      throw new Error(r.stderr.trim() || text || "merge failed");
    }
    const conflicts = parsed.conflicts;
    if (Array.isArray(conflicts) && conflicts.length) {
      return { conflicts: conflicts.map(String) };
    }
    if (parsed.ok === false) {
      throw new Error(String(parsed.error || "merge failed"));
    }
    return { commit: String(parsed.commit || "") };
  }

  async daemonInfo(name: string): Promise<DaemonInfo> {
    const st = await this.requireLive(name);
    return (await runCtlJson(st.socket!, ["status"])) as DaemonInfo;
  }

  async memoryStats(name: string): Promise<MemoryStats> {
    const st = await this.requireLive(name);
    const r = await runAgentvfsCtl(["--json", "--sock", st.socket!, "raw", "stats.memory"]);
    const parsed = JSON.parse(r.stdout.trim() || "{}") as MemoryStats;
    if (r.code !== 0 && parsed.ok === false) {
      throw new Error("stats.memory failed");
    }
    return parsed;
  }

  async telemetry(name: string): Promise<TelemetryStatus> {
    const st = await this.requireLive(name);
    const r = await runAgentvfsCtl([
      "--json",
      "--sock",
      st.socket!,
      "raw",
      "telemetry.status",
    ]);
    const parsed = JSON.parse(r.stdout.trim() || "{}") as TelemetryStatus;
    return { backends: parsed.backends ?? [] };
  }

  async gc(
    name: string,
    opts: { dryRun: boolean; keepLast?: number; keepLabels?: string[] },
  ): Promise<GcResult> {
    const st = await this.requireLive(name);
    const parts = ["gc.run", `dry_run=${opts.dryRun ? "1" : "0"}`];
    if (opts.keepLast && opts.keepLast > 0) parts.push(`keep_last=${opts.keepLast}`);
    for (const label of opts.keepLabels ?? []) {
      if (label.trim()) parts.push(`keep_label=${label.trim()}`);
    }
    const r = await runAgentvfsCtl(["--json", "--sock", st.socket!, "raw", parts.join(" ")]);
    const parsed = JSON.parse(r.stdout.trim() || "{}") as GcResult;
    if (parsed.ok === false) throw new Error(parsed.error || "gc failed");
    return parsed;
  }
}
