import { spawn } from "child_process";
import { createHash } from "crypto";
import { link, lstat, mkdir, readdir, unlink, writeFile } from "fs/promises";
import { dirname, join, resolve } from "path";

export type BackendKind = "legacy" | "repo";

export interface RepoWorkspace {
  id: string;
  branch: string;
  root: string;
}

export interface RepoCheckpointOpts {
  label: string;
  sessionId: string;
  turnIndex: number;
  trigger: string;
}

const REPO_TIMEOUT_MS = 30000;
const MAX_REPLY_BYTES = 64 << 20;

export class RepoError extends Error {
  readonly kind: string;

  constructor(kind: string, message: string) {
    super(`${kind}: ${message}`);
    this.name = "RepoError";
    this.kind = kind;
  }
}

function runRepo(socket: string, args: string[], timeout = REPO_TIMEOUT_MS): Promise<any> {
  return new Promise((resolve, reject) => {
    const proc = spawn(process.env.AGENTVFS_REPO_BIN ?? "agentvfs-repo", ["--socket", socket, ...args], {
      stdio: ["ignore", "pipe", "pipe"],
    });
    let stdout = "";
    let stderr = "";
    let settled = false;
    const timer = setTimeout(() => {
      if (settled) return;
      settled = true;
      proc.kill("SIGTERM");
      reject(new RepoError("timeout", `agentvfs-repo timeout (${timeout}ms)`));
    }, timeout);

    proc.stdout.on("data", (chunk) => {
      stdout += chunk;
      if (Buffer.byteLength(stdout) > MAX_REPLY_BYTES) {
        proc.kill("SIGTERM");
      }
    });
    proc.stderr.on("data", (chunk) => {
      stderr += chunk;
    });
    proc.on("error", (error) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      reject(error);
    });
    proc.on("close", (code) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      let reply: any;
      try {
        reply = JSON.parse(stdout);
      } catch {
        reject(new RepoError("io", stderr.trim() || `invalid response from agentvfs-repo: ${stdout}`));
        return;
      }
      if (reply?.ok === true && "result" in reply) {
        resolve(reply.result);
        return;
      }
      const kind = typeof reply?.error?.kind === "string" ? reply.error.kind : "io";
      const message = typeof reply?.error?.message === "string"
        ? reply.error.message
        : stderr.trim() || `agentvfs-repo exited ${code}`;
      reject(new RepoError(kind, message));
    });
  });
}

function isNotFound(error: unknown): boolean {
  return error instanceof RepoError && error.kind === "not_found";
}

export async function repoShutdown(socket: string): Promise<any> {
  return runRepo(socket, ["shutdown"]);
}

export async function pingRepo(socket: string): Promise<any | null> {
  try {
    return await runRepo(socket, ["ping"], 5000);
  } catch {
    return null;
  }
}

function workspaceId(root: string): string {
  return `pi-${createHash("sha256").update(root).digest("hex").slice(0, 16)}`;
}

async function bootstrapMetadata(root: string, branch: string): Promise<void> {
  const dir = join(root, ".agentvfs");
  const path = join(dir, "workspace.json");
  try {
    await lstat(path);
    return;
  } catch (error: any) {
    if (error?.code !== "ENOENT") throw error;
  }
  await mkdir(dir, { recursive: true });
  const dirStat = await lstat(dir);
  if (dirStat.isSymbolicLink()) {
    throw new RepoError("invalid_input", `${dir} must not be a symlink`);
  }
  const metadata = {
    format: 1,
    branch,
    materialized_head: null,
    committed_head: null,
  };
  const tmp = join(dir, `.workspace-${process.pid}-${Date.now()}.tmp`);
  try {
    await writeFile(tmp, JSON.stringify(metadata, null, 2), { flag: "wx" });
    try {
      await link(tmp, path);
    } catch (error: any) {
      if (error?.code !== "EEXIST") throw error;
    }
  } finally {
    await unlink(tmp).catch(() => undefined);
  }
}

async function findWorkspaceMetadataRoot(cwd: string): Promise<string | null> {
  let current = resolve(cwd);
  while (true) {
    try {
      await lstat(join(current, ".agentvfs", "workspace.json"));
      return current;
    } catch (error: any) {
      if (error?.code !== "ENOENT") throw error;
    }
    const parent = dirname(current);
    if (parent === current) return null;
    current = parent;
  }
}

export async function ensureRepoWorkspace(socket: string, rootPath: string): Promise<RepoWorkspace> {
  const root = process.env.PI_AGENTVFS_WORKSPACE_ROOT
    ? resolve(process.env.PI_AGENTVFS_WORKSPACE_ROOT)
    : (await findWorkspaceMetadataRoot(rootPath)) ?? resolve(rootPath);
  const id = workspaceId(root);
  const before = await readdir(root).catch((error: any) => {
    if (error?.code === "ENOENT") return [];
    throw error;
  });
  try {
    const current = await runRepo(socket, ["status", "--workspace", id]);
    return { id, branch: current.branch ?? "main", root };
  } catch (error) {
    if (!isNotFound(error)) throw error;
  }

  try {
    const attached = await runRepo(socket, ["workspace-attach", "--workspace", id, "--root", root]);
    return { id, branch: attached.branch ?? "main", root };
  } catch (error) {
    if (!isNotFound(error)) throw error;
  }

  const probe = `${id}-probe-${process.pid}-${Date.now()}`;
  let headInfo: any;
  try {
    headInfo = await runRepo(socket, ["workspace-attach", "--workspace", probe, "--branch", "main"]);
  } catch (error) {
    if (!isNotFound(error)) throw error;
    try {
      headInfo = await runRepo(socket, ["workspace-create", "--workspace", probe, "--branch", "main"]);
    } catch (createError) {
      if (!(createError instanceof RepoError && createError.kind === "conflict")) {
        throw createError;
      }
      headInfo = await runRepo(socket, ["status", "--workspace", probe]);
    }
  }
  await runRepo(socket, ["workspace-detach", "--workspace", probe]);
  if (headInfo.head && before.length > 0) {
    throw new RepoError(
      "invalid_input",
      `refusing to bootstrap non-empty ${root} at existing main head ${headInfo.head}; use a separate store or an empty directory`,
    );
  }
  if (before.length === 0) {
    const args = ["workspace-create", "--workspace", id, "--branch", "main", "--root", root];
    if (headInfo.head) args.push("--from", headInfo.head);
    const created = await runRepo(socket, args);
    return { id, branch: created.branch ?? "main", root };
  }
  await bootstrapMetadata(root, "main");
  const attached = await runRepo(socket, ["workspace-attach", "--workspace", id, "--root", root]);
  return { id, branch: attached.branch ?? "main", root };
}

export async function repoCreateWorkspace(
  socket: string,
  rootPath: string,
  branch: string,
  from: string | null,
): Promise<RepoWorkspace> {
  const root = resolve(rootPath);
  const id = workspaceId(root);
  const before = await readdir(root).catch((error: any) => {
    if (error?.code === "ENOENT") return [];
    throw error;
  });
  if (from && before.length > 0) {
    throw new RepoError(
      "invalid_input",
      `refusing to create ${branch} over unrelated files in ${root}; use an empty directory`,
    );
  }
  try {
    const attached = await runRepo(socket, ["workspace-attach", "--workspace", id, "--root", root]);
    return { id, branch: attached.branch ?? branch, root };
  } catch (error) {
    if (!isNotFound(error)) throw error;
  }
  let headInfo: any;
  try {
    headInfo = await runRepo(socket, [
      "workspace-create",
      "--workspace", id,
      "--branch", branch,
      ...(from ? ["--from", from] : []),
    ]);
  } catch (error) {
    if (!(error instanceof RepoError && error.kind === "conflict")) throw error;
    headInfo = await runRepo(socket, ["workspace-attach", "--workspace", id, "--branch", branch]);
  }
  await runRepo(socket, ["workspace-detach", "--workspace", id]);
  if (headInfo.head && before.length > 0) {
    throw new RepoError(
      "invalid_input",
      `refusing to create ${branch} over unrelated files in ${root}; use an empty directory`,
    );
  }
  if (before.length === 0) {
    const args = ["workspace-create", "--workspace", id, "--branch", branch, "--root", root];
    if (headInfo.head) args.push("--from", headInfo.head);
    const created = await runRepo(socket, args);
    return { id, branch: created.branch ?? branch, root };
  }
  await bootstrapMetadata(root, branch);
  const attached = await runRepo(socket, ["workspace-attach", "--workspace", id, "--root", root]);
  return { id, branch: attached.branch ?? branch, root };
}

export async function repoAttachBranch(
  socket: string,
  workspace: string,
  branch: string,
): Promise<RepoWorkspace> {
  await runRepo(socket, ["workspace-attach", "--workspace", workspace, "--branch", branch]);
  return { id: workspace, branch, root: "" };
}

export async function repoAttachStaleRoot(socket: string, workspace: RepoWorkspace): Promise<any> {
  return runRepo(socket, [
    "workspace-attach",
    "--workspace", workspace.id,
    "--root", workspace.root,
    "--allow-stale",
  ]);
}

export async function repoDetachWorkspace(socket: string, workspace: RepoWorkspace): Promise<any> {
  return runRepo(socket, ["workspace-detach", "--workspace", workspace.id]);
}

export async function repoRefresh(socket: string, workspace: RepoWorkspace): Promise<any> {
  return runRepo(socket, ["refresh", "--workspace", workspace.id]);
}

export async function repoFanInStatus(socket: string, operationId: string): Promise<any> {
  return runRepo(socket, ["fan-in-status", "--operation-id", operationId]);
}

export async function repoFanInContinue(
  socket: string,
  workspace: RepoWorkspace,
  operationId: string,
): Promise<any> {
  const result = await runRepo(socket, [
    "fan-in-continue",
    "--workspace", workspace.id,
    "--operation-id", operationId,
  ]);
  return result.report;
}

export async function repoMergeStatus(socket: string, plan: string): Promise<any> {
  return runRepo(socket, ["merge-status", "--plan", plan]);
}

export async function repoMergeResolveWorkspace(
  socket: string,
  plan: string,
  path: string,
  workspace: RepoWorkspace,
): Promise<any> {
  return runRepo(socket, [
    "merge-resolve",
    "--plan", plan,
    "--path", path,
    "--resolution", "workspace",
    "--workspace", workspace.id,
  ]);
}

export async function repoShow(socket: string, target: string): Promise<any> {
  return runRepo(socket, ["show", "--target", target]);
}

export async function repoCommit(
  socket: string,
  workspace: RepoWorkspace,
  opts: RepoCheckpointOpts,
): Promise<{ commitHash: string; timestamp: number }> {
  const args = [
    "commit",
    "--workspace", workspace.id,
    "--agent", opts.sessionId,
    "--task", "pi",
    "--turn", String(opts.turnIndex),
    "--label", opts.label,
  ];
  const result = await runRepo(socket, args);
  await runRepo(socket, ["checkpoint"]);
  return { commitHash: result.commit, timestamp: Date.now() };
}

export async function repoReset(socket: string, workspace: RepoWorkspace, target: string): Promise<string> {
  try {
    const result = await runRepo(socket, [
      "reset",
      "--workspace", workspace.id,
      "--target", target,
    ]);
    return result.head;
  } catch (error) {
    let head: string;
    try {
      const status = await repoStatus(socket, workspace);
      head = status.head ?? "unborn";
    } catch {
      throw error;
    }
    const message = error instanceof Error ? error.message : String(error);
    throw new RepoError(
      error instanceof RepoError ? error.kind : "io",
      `${message} (head after reset attempt: ${head})`,
    );
  }
}

export async function repoStatus(socket: string, workspace: RepoWorkspace): Promise<any> {
  return runRepo(socket, ["status", "--workspace", workspace.id]);
}

export async function repoWatch(
  socket: string,
  workspace: RepoWorkspace,
  knownHead: string | null,
  timeoutMs = 30000,
): Promise<any> {
  const args = ["watch", "--workspace", workspace.id, "--timeout-ms", String(timeoutMs)];
  if (knownHead) args.push("--known-head", knownHead);
  return runRepo(socket, args, timeoutMs + 5000);
}

export async function repoFanIn(
  socket: string,
  workspace: RepoWorkspace,
  operationId: string,
  sources: string[],
  continueOnConflict = false,
): Promise<any> {
  const args = [
    "fan-in",
    "--workspace", workspace.id,
    "--operation-id", operationId,
  ];
  for (const source of sources) args.push("--source", source);
  if (continueOnConflict) args.push("--continue-on-conflict");
  return runRepo(socket, args);
}
