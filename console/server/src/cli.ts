import { spawn, execFileSync } from "node:child_process";
import fs from "node:fs/promises";
import fsSync from "node:fs";
import os from "node:os";
import path from "node:path";

export function defaultWorkspaceRoot(): string {
  if (process.env.AGENTVFS_ROOT) return process.env.AGENTVFS_ROOT;
  const xdg = process.env.XDG_RUNTIME_DIR;
  if (xdg) return path.join(xdg, "agentvfs");
  return path.join("/tmp", `agentvfs-${process.getuid?.() ?? "user"}`);
}

export function agentvfsBin(): string {
  return process.env.AGENTVFS_BIN || "agentvfs";
}

export function agentvfsCtlBin(): string {
  if (process.env.AGENTVFS_CTL) return process.env.AGENTVFS_CTL;
  const bin = agentvfsBin();
  const candidates: string[] = [];
  const pushSibling = (agentvfsPath: string) => {
    candidates.push(path.join(path.dirname(agentvfsPath), "agentvfs-ctl"));
  };
  if (bin.includes("/") || bin.includes("\\")) {
    try {
      pushSibling(fsSync.realpathSync(bin));
    } catch {
      pushSibling(bin);
    }
  } else {
    try {
      const which = execFileSync("which", [bin], { encoding: "utf8" }).trim();
      if (which) {
        try {
          pushSibling(fsSync.realpathSync(which));
        } catch {
          pushSibling(which);
        }
      }
    } catch {
      /* PATH lookup failed */
    }
  }
  for (const c of candidates) {
    try {
      fsSync.accessSync(c, fsSync.constants.X_OK);
      return c;
    } catch {
      /* try next */
    }
  }
  return "agentvfs-ctl";
}

export function historyRoot(): string {
  return (
    process.env.AGENTVFS_CONSOLE_DATA ||
    path.join(os.homedir(), ".local", "share", "agentvfs-console")
  );
}

export function parseKeyValue(text: string): Record<string, string> {
  const out: Record<string, string> = {};
  for (const line of text.split(/\r?\n/)) {
    const i = line.indexOf("=");
    if (i <= 0) continue;
    out[line.slice(0, i)] = line.slice(i + 1);
  }
  return out;
}

export function parseListTsv(text: string): Array<{
  name: string;
  status: string;
  mount: string;
}> {
  return text
    .split(/\r?\n/)
    .map((l) => l.trimEnd())
    .filter(Boolean)
    .map((line) => {
      const [name, status, mount] = line.split("\t");
      return { name: name ?? "", status: status ?? "", mount: mount ?? "" };
    })
    .filter((r) => r.name);
}

export function parseLogTsv(text: string): Array<{
  hash: string;
  label: string;
  at: string;
}> {
  return text
    .split(/\r?\n/)
    .map((l) => l.trimEnd())
    .filter(Boolean)
    .map((line) => {
      const [hash, label, at] = line.split("\t");
      return { hash: hash ?? "", label: label ?? "", at: at ?? "" };
    })
    .filter((r) => r.hash);
}

export interface RunResult {
  code: number;
  stdout: string;
  stderr: string;
}

export function runAgentvfs(args: string[]): Promise<RunResult> {
  return runBin(agentvfsBin(), args);
}

export function runAgentvfsCtl(args: string[]): Promise<RunResult> {
  return runBin(agentvfsCtlBin(), args);
}

function runBin(bin: string, args: string[]): Promise<RunResult> {
  return new Promise((resolve, reject) => {
    const child = spawn(bin, args, { env: process.env });
    let stdout = "";
    let stderr = "";
    child.stdout.on("data", (d) => {
      stdout += d.toString();
    });
    child.stderr.on("data", (d) => {
      stderr += d.toString();
    });
    child.on("error", (err) => reject(err));
    child.on("close", (code) => {
      resolve({ code: code ?? 1, stdout, stderr });
    });
  });
}

export async function runCtlJson(
  socket: string,
  args: string[],
): Promise<Record<string, unknown>> {
  const r = await runAgentvfsCtl(["--json", "--sock", socket, ...args]);
  const text = r.stdout.trim() || r.stderr.trim();
  let parsed: Record<string, unknown> = {};
  try {
    parsed = text ? (JSON.parse(text) as Record<string, unknown>) : {};
  } catch {
    if (r.code !== 0) throw new Error(r.stderr.trim() || text || "ctl failed");
    throw new Error("ctl returned non-JSON");
  }
  if (parsed.ok === false || (r.code !== 0 && parsed.ok !== true)) {
    const err = String(parsed.error || r.stderr.trim() || "ctl error");
    const conflicts = parsed.conflicts;
    if (Array.isArray(conflicts) && conflicts.length) {
      throw new Error(`${err}: ${conflicts.join(", ")}`);
    }
    throw new Error(err);
  }
  return parsed;
}

export async function probeAgentvfs(): Promise<boolean> {
  if (process.env.MOCK === "1" || process.env.MOCK === "true") return false;
  try {
    const r = await runAgentvfs(["workspace", "list", "--root", defaultWorkspaceRoot()]);
    return r.code === 0 || r.code === 1;
  } catch {
    return false;
  }
}

export async function readHistory(name: string): Promise<
  Array<{ label: string; hash: string; at: string }>
> {
  const file = path.join(historyRoot(), name, "history.json");
  try {
    const raw = await fs.readFile(file, "utf8");
    const data = JSON.parse(raw);
    return Array.isArray(data) ? data : [];
  } catch {
    return [];
  }
}

export async function appendHistory(
  name: string,
  entry: { label: string; hash: string; at: string },
): Promise<void> {
  const dir = path.join(historyRoot(), name);
  await fs.mkdir(dir, { recursive: true });
  const file = path.join(dir, "history.json");
  const list = await readHistory(name);
  list.unshift(entry);
  await fs.writeFile(file, JSON.stringify(list, null, 2));
}

export function resolveUnderMount(mount: string, relPath: string): string {
  const base = path.resolve(mount);
  const cleaned = relPath === "" || relPath === "." ? "." : relPath;
  const target = path.resolve(base, cleaned);
  if (target !== base && !target.startsWith(base + path.sep)) {
    throw new Error("path escapes workspace mount");
  }
  return target;
}

export function guessMime(relPath: string): string {
  const ext = path.extname(relPath).toLowerCase();
  const map: Record<string, string> = {
    ".png": "image/png",
    ".jpg": "image/jpeg",
    ".jpeg": "image/jpeg",
    ".gif": "image/gif",
    ".webp": "image/webp",
    ".svg": "image/svg+xml",
    ".json": "application/json",
    ".md": "text/markdown",
    ".ts": "text/plain",
    ".tsx": "text/plain",
    ".js": "text/plain",
    ".css": "text/plain",
    ".html": "text/html",
    ".txt": "text/plain",
  };
  return map[ext] || "application/octet-stream";
}

export function isProbablyText(buf: Buffer): boolean {
  if (buf.includes(0)) return false;
  const sample = buf.subarray(0, Math.min(buf.length, 8000));
  let weird = 0;
  for (const b of sample) {
    if (b < 9 || (b > 13 && b < 32)) weird++;
  }
  return weird / Math.max(sample.length, 1) < 0.05;
}
