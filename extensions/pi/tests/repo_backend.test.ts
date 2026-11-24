import test from "node:test";
import assert from "node:assert/strict";
import { spawn, type ChildProcess } from "child_process";
import { existsSync } from "node:fs";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

import {
  createCheckpoint,
  rollbackTo,
} from "../src/core.js";
import {
  ensureRepoWorkspace,
  pingRepo,
  repoCreateWorkspace,
  repoFanIn,
  repoFanInStatus,
  repoRefresh,
  repoShow,
  repoShutdown,
  repoWatch,
} from "../src/repo_backend.js";
import { createInitialState } from "../src/state.js";
import { handleTreeRestore, runRewindFlow } from "../src/commands.js";

const REPO_BIN = process.env.AGENTVFS_REPO_BIN
  ?? `${process.cwd()}/target/debug/agentvfs-repo`;
const HAS_REPO = existsSync(REPO_BIN);

class Sidecar {
  process: ChildProcess | null = null;
  readonly dir: string;
  readonly socket: string;

  constructor(dir: string, socket: string) {
    this.dir = dir;
    this.socket = socket;
  }

  async start(): Promise<void> {
    try {
      this.process = spawn(REPO_BIN, ["serve", "--store", join(this.dir, "store"), "--socket", this.socket], {
        stdio: ["ignore", "ignore", "ignore"],
      });
      const deadline = Date.now() + 10_000;
      while (Date.now() < deadline) {
        if (this.process.exitCode !== null) throw new Error("sidecar exited during startup");
        if (await pingRepo(this.socket)) return;
        await new Promise((resolve) => setTimeout(resolve, 25));
      }
      throw new Error("sidecar did not answer ping");
    } catch (error) {
      await this.stop();
      throw error;
    }
  }

  async stop(): Promise<void> {
    if (!this.process || this.process.exitCode !== null || this.process.killed) return;
    try {
      await repoShutdown(this.socket);
    } catch {
      this.process.kill("SIGKILL");
    }
    const exited = await Promise.race([
      new Promise((resolve) => this.process!.once("close", () => resolve(true))),
      new Promise((resolve) => setTimeout(() => resolve(false), 5_000)),
    ]);
    if (!exited) {
      this.process.kill("SIGKILL");
      await Promise.race([
        new Promise((resolve) => this.process!.once("close", resolve)),
        new Promise((resolve) => setTimeout(resolve, 5_000)),
      ]);
    }
  }

  async kill9(): Promise<void> {
    if (!this.process || this.process.exitCode !== null) return;
    this.process.kill("SIGKILL");
    await new Promise((resolve) => this.process!.once("close", resolve));
  }
}

async function tempdir(prefix: string): Promise<string> {
  return mkdtemp(join(tmpdir(), prefix));
}

function checkpoint(id: string, hash: string, backend: "repo", timestamp: number) {
  return {
    id,
    label: id,
    commitHash: hash,
    sessionId: "session-1",
    turnIndex: 0,
    trigger: "resume" as const,
    timestamp,
    backend,
  };
}

function treeContext(state: any) {
  return {
    hasUI: true,
    sessionManager: {
      getBranch: () => [state.checkpoints.get("cp1")].map((cp) => ({
        type: "custom",
        customType: "agentvfs_checkpoint",
        data: { commitHash: cp.commitHash },
      })),
      getEntry: () => ({ timestamp: new Date().toISOString() }),
      getSessionId: () => "session-1",
    },
    ui: {
      notify: () => undefined,
      select: async () => "↩ Undo last rewind",
      setStatus: () => undefined,
    },
  };
}

test("repo backend preserves files, /tree restore, and undo", { skip: !HAS_REPO }, async () => {
  const dir = await tempdir("agentvfs-pi-basic-");
  const project = join(dir, "project");
  const store = join(dir, "authority");
  const socket = join(dir, "repo.sock");
  await mkdir(project, { recursive: true });
  await writeFile(join(project, "base.txt"), "base-v1");
  await writeFile(join(project, "nested.txt"), "keep me");
  const sidecar = new Sidecar(store, socket);
  await sidecar.start();
  const previousXdg = process.env.XDG_STATE_HOME;
  process.env.XDG_STATE_HOME = join(dir, "state");

  try {
    const workspace = await ensureRepoWorkspace(socket, project);
    assert.equal(workspace.branch, "main");
    assert.equal(await readFile(join(project, "base.txt"), "utf8"), "base-v1");
    assert.equal(await readFile(join(project, "nested.txt"), "utf8"), "keep me");

    const base = await createCheckpoint({
      socket,
      id: "base",
      label: "base",
      sessionId: "session-1",
      turnIndex: 0,
      trigger: "resume",
      backend: "repo",
      workspace,
    });
    await writeFile(join(project, "base.txt"), "base-v2");
    await writeFile(join(project, "new.txt"), "new");
    const later = await createCheckpoint({
      socket,
      id: "later",
      label: "later",
      sessionId: "session-1",
      turnIndex: 1,
      trigger: "tool",
      backend: "repo",
      workspace,
    });

    const state = createInitialState();
    Object.assign(state, {
      agentvfsAvailable: true,
      socketPath: socket,
      backend: "repo" as const,
      workspace,
      mountPoint: project,
      sessionId: "session-1",
      workspaceRoot: project,
    });
    const cp1 = checkpoint("cp1", base.commitHash, "repo", 1);
    const cp2 = checkpoint("cp2", later.commitHash, "repo", 2);
    state.checkpoints.set(cp1.id, cp1);
    state.checkpoints.set(cp2.id, cp2);
    state.resumeCheckpoint = cp1;

    await handleTreeRestore(state, { preparation: { targetId: "tree-node" } }, treeContext(state));
    assert.equal(await readFile(join(project, "base.txt"), "utf8"), "base-v1");
    assert.equal(existsSync(join(project, "new.txt")), false);
    assert.equal(state.redoStack.length, 1);
    assert.equal(state.lastTreeRestore?.mode, "entry");

    await runRewindFlow(state, treeContext(state));
    assert.equal(await readFile(join(project, "base.txt"), "utf8"), "base-v2");
    assert.equal(await readFile(join(project, "new.txt"), "utf8"), "new");
    assert.equal(state.redoStack.length, 1, "undo also records a safety checkpoint");
  } finally {
    await sidecar.stop();
    if (previousXdg === undefined) {
      delete process.env.XDG_STATE_HOME;
    } else {
      process.env.XDG_STATE_HOME = previousXdg;
    }
    await rm(dir, { recursive: true, force: true });
  }
});

test("watch, fan-in, and authority restart preserve collaboration history", { skip: !HAS_REPO }, async () => {
  const dir = await tempdir("agentvfs-pi-collab-");
  const mainRoot = join(dir, "main");
  const aRoot = join(dir, "agent-a");
  const bRoot = join(dir, "agent-b");
  const store = join(dir, "authority");
  const socket = join(dir, "repo.sock");
  await mkdir(mainRoot, { recursive: true });
  await writeFile(join(mainRoot, "base.txt"), "base");
  const sidecar = new Sidecar(store, socket);
  await sidecar.start();

  try {
    const main = await ensureRepoWorkspace(socket, mainRoot);
    const base = await createCheckpoint({
      socket,
      id: "base",
      label: "base",
      sessionId: "session-1",
      turnIndex: 0,
      trigger: "resume",
      backend: "repo",
      workspace: main,
    });
    const a = await repoCreateWorkspace(socket, aRoot, "agents/a", base.commitHash);
    const b = await repoCreateWorkspace(socket, bRoot, "agents/b", base.commitHash);
    assert.equal(await readFile(join(aRoot, "base.txt"), "utf8"), "base");
    assert.equal(await readFile(join(bRoot, "base.txt"), "utf8"), "base");

    const watched = repoWatch(socket, a, base.commitHash, 5_000);
    await new Promise((resolve) => setTimeout(resolve, 50));
    await writeFile(join(aRoot, "a.txt"), "from A");
    const headA = (await createCheckpoint({
      socket,
      id: "agent-a",
      label: "agent-a",
      sessionId: "agent-a",
      turnIndex: 1,
      trigger: "tool",
      backend: "repo",
      workspace: a,
    })).commitHash;
    const watch = await watched;
    assert.equal(watch.changed, true);
    assert.equal(watch.head, headA);

    await writeFile(join(bRoot, "b.txt"), "from B");
    const headB = (await createCheckpoint({
      socket,
      id: "agent-b",
      label: "agent-b",
      sessionId: "agent-b",
      turnIndex: 1,
      trigger: "tool",
      backend: "repo",
      workspace: b,
    })).commitHash;
    await writeFile(join(mainRoot, "parent.txt"), "parent");
    const parent = (await createCheckpoint({
      socket,
      id: "parent",
      label: "parent",
      sessionId: "session-1",
      turnIndex: 1,
      trigger: "tool",
      backend: "repo",
      workspace: main,
    })).commitHash;

    const operation = `pi-test-${process.pid}-${Date.now()}`;
    const result = await repoFanIn(socket, main, operation, [a.branch, b.branch], false);
    assert.equal(result.report.status, "Complete");
    const firstMerge = result.report.steps[0].status.Integrated.commit;
    const firstParents = (await repoShow(socket, firstMerge)).commit.commit.parents;
    assert.deepEqual(firstParents, [parent, headA]);
    const finalHead = result.report.final_head;
    const finalParents = (await repoShow(socket, finalHead)).commit.commit.parents;
    assert.deepEqual(finalParents, [firstMerge, headB]);

    await repoRefresh(socket, main);
    assert.equal(await readFile(join(mainRoot, "a.txt"), "utf8"), "from A");
    assert.equal(await readFile(join(mainRoot, "b.txt"), "utf8"), "from B");
    assert.equal(await readFile(join(mainRoot, "parent.txt"), "utf8"), "parent");

    await sidecar.kill9();
    const restarted = new Sidecar(store, join(dir, "repo-restart.sock"));
    await restarted.start();
    try {
      const recovered = await repoFanInStatus(restarted.socket, operation);
      assert.equal(recovered.report.final_head, finalHead);
      const reattached = await ensureRepoWorkspace(restarted.socket, mainRoot);
      assert.equal(reattached.branch, "main");
      assert.equal(await readFile(join(mainRoot, "a.txt"), "utf8"), "from A");
    } finally {
      await restarted.stop();
    }
  } finally {
    await sidecar.stop();
    await rm(dir, { recursive: true, force: true });
  }
});


test("bootstrap refuses to replace an existing head on an unrelated nonempty root", { skip: !HAS_REPO }, async () => {
  const dir = await tempdir("agentvfs-pi-guard-");
  const mainRoot = join(dir, "main");
  const otherRoot = join(dir, "other");
  const store = join(dir, "authority");
  const socket = join(dir, "repo.sock");
  await mkdir(mainRoot, { recursive: true });
  await writeFile(join(mainRoot, "base.txt"), "base");
  const sidecar = new Sidecar(store, socket);
  await sidecar.start();

  try {
    const main = await ensureRepoWorkspace(socket, mainRoot);
    const base = await createCheckpoint({
      socket,
      id: "base",
      label: "base",
      sessionId: "session-1",
      turnIndex: 0,
      trigger: "resume",
      backend: "repo",
      workspace: main,
    });
    await mkdir(otherRoot, { recursive: true });
    await writeFile(join(otherRoot, "unrelated.txt"), "unrelated");
    await assert.rejects(
      ensureRepoWorkspace(socket, otherRoot),
      /refusing to bootstrap non-empty/,
    );
    await assert.rejects(
      repoCreateWorkspace(socket, otherRoot, "agents/other", base.commitHash),
      /refusing to create agents\/other/,
    );
    assert.equal(await readFile(join(otherRoot, "unrelated.txt"), "utf8"), "unrelated");
    const shown = await repoShow(socket, base.commitHash);
    assert.equal(shown.entries.some((entry) => entry.path === "/base.txt"), true);
    assert.equal(shown.entries.some((entry) => entry.path === "/unrelated.txt"), false);
  } finally {
    await sidecar.stop();
    await rm(dir, { recursive: true, force: true });
  }
});
