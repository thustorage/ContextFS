import test from "node:test";
import assert from "node:assert/strict";
import { spawn, type ChildProcess } from "node:child_process";
import { existsSync } from "node:fs";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import {
  pingRepo,
  repoAttachBranch,
  repoAttachStaleRoot,
  repoCommit,
  repoCreateWorkspace,
  repoDetachWorkspace,
  repoFanIn,
  repoFanInContinue,
  repoMergeResolveWorkspace,
  repoRefresh,
  repoShow,
  repoShutdown,
  repoStatus,
  type RepoWorkspace,
} from "../src/repo_backend.js";
import agentvfsExtension from "../src/index.js";

const REPO_ROOT = fileURLToPath(new URL("../../../", import.meta.url));
const REPO_BIN = process.env.AGENTVFS_REPO_BIN
  ?? join(REPO_ROOT, "target/debug/agentvfs-repo");
const PI_ROOT = join(REPO_ROOT, "thirdparty/pi");
const HAS_REPO = existsSync(REPO_BIN);
const HAS_FAUX = existsSync(join(PI_ROOT, "node_modules"));

class Sidecar {
  process: ChildProcess | null = null;
  readonly dir: string;
  readonly socket: string;

  constructor(dir: string, socket: string) {
    this.dir = dir;
    this.socket = socket;
  }

  async start(): Promise<void> {
    this.process = spawn(REPO_BIN, ["serve", "--store", this.dir, "--socket", this.socket], {
      stdio: ["ignore", "ignore", "ignore"],
    });
    const deadline = Date.now() + 10_000;
    while (Date.now() < deadline) {
      if (this.process.exitCode !== null) throw new Error("sidecar exited during startup");
      if (await pingRepo(this.socket)) return;
      await new Promise((resolve) => setTimeout(resolve, 25));
    }
    throw new Error("sidecar did not answer ping");
  }

  async stop(): Promise<void> {
    if (!this.process || this.process.exitCode !== null) return;
    try {
      await repoShutdown(this.socket);
    } catch {
      this.process.kill("SIGKILL");
    }
    await Promise.race([
      new Promise((resolve) => this.process!.once("close", resolve)),
      new Promise((resolve) => setTimeout(resolve, 5_000)),
    ]);
    if (this.process.exitCode === null) this.process.kill("SIGKILL");
  }
}

function checkpoint(sessionId: string, turnIndex: number, label: string) {
  return { sessionId, turnIndex, label, trigger: "test" };
}

test("faux Pi sessions publish custom multi-agent resolutions", {
  skip: !HAS_REPO || !HAS_FAUX,
  timeout: 60_000,
}, async () => {
  const { createHarness } = await import("../../../thirdparty/pi/packages/coding-agent/test/suite/harness.ts");
  const { fauxAssistantMessage, fauxToolCall } = await import("../../../thirdparty/pi/packages/ai/src/index.ts");
  const dir = await mkdtemp(join(tmpdir(), "agentvfs-pi-p145-"));
  const sidecar = new Sidecar(join(dir, "store"), join(dir, "repo.sock"));
  const previous = {
    socket: process.env.AGENTVFS_SOCK,
    backend: process.env.AGENTVFS_BACKEND,
    root: process.env.PI_AGENTVFS_WORKSPACE_ROOT,
  };

  async function runPi(workspace: RepoWorkspace, path: string, content: string): Promise<string> {
    process.env.AGENTVFS_SOCK = sidecar.socket;
    process.env.AGENTVFS_BACKEND = "repo";
    process.env.PI_AGENTVFS_WORKSPACE_ROOT = workspace.root;
    const writeTool = {
      name: "write",
      label: "Write",
      description: "Write one test file",
      parameters: {
        type: "object",
        properties: { path: { type: "string" }, content: { type: "string" } },
        required: ["path", "content"],
      },
      execute: async (_id: string, params: unknown) => {
        const input = params as { path: string; content: string };
        const target = join(workspace.root, input.path);
        await mkdir(dirname(target), { recursive: true });
        await writeFile(target, input.content);
        return { content: [{ type: "text", text: `wrote ${input.path}` }] };
      },
    };
    const harness = await createHarness({
      tools: [writeTool],
      extensionFactories: [agentvfsExtension],
    });
    try {
      harness.setResponses([
        fauxAssistantMessage(fauxToolCall("write", { path, content }), { stopReason: "toolUse" }),
        fauxAssistantMessage("done"),
      ]);
      await harness.session.prompt("make the requested edit");
      assert.equal(harness.getPendingResponseCount(), 0);
    } finally {
      harness.cleanup();
    }
    return (await repoStatus(sidecar.socket, workspace)).head;
  }

  try {
    await sidecar.start();
    const mainRoot = join(dir, "main");
    const main = await repoCreateWorkspace(sidecar.socket, mainRoot, "main", null);
    await writeFile(join(mainRoot, "shared.json"), '{"owner":"base"}');
    const base = (await repoCommit(
      sidecar.socket,
      main,
      checkpoint("coordinator", 0, "base"),
    )).commitHash;

    const agents: RepoWorkspace[] = [];
    for (const name of ["a", "b", "c"]) {
      const workspace = await repoCreateWorkspace(
        sidecar.socket,
        join(dir, `agent-${name}`),
        `agents/${name}/main`,
        base,
      );
      agents.push(workspace);
    }

    const headA = await runPi(agents[0], "notes/a.md", "from agent A");
    const headB = await runPi(agents[1], "shared.json", '{"owner":"agent-B"}');
    const headC = await runPi(agents[2], "notes/c.md", "from agent C");
    for (const head of [headA, headB, headC]) assert.notEqual(head, base);

    await writeFile(join(mainRoot, "shared.json"), '{"owner":"main"}');
    const parent = (await repoCommit(
      sidecar.socket,
      main,
      checkpoint("coordinator", 1, "advance-main"),
    )).commitHash;
    await repoDetachWorkspace(sidecar.socket, main);
    const integration = await repoAttachBranch(sidecar.socket, "main-integration", "main");
    const operation = `pi-p145-${Date.now()}`;
    const initial = await repoFanIn(
      sidecar.socket,
      integration,
      operation,
      agents.map((agent) => agent.branch),
      true,
    );
    assert.equal(initial.report.status, "CompletedWithIssues");
    const mergeA = initial.report.steps[0].status.Integrated.commit;
    const plan = initial.report.steps[1].status.Conflicted.plan;
    const mergeC = initial.report.steps[2].status.Integrated.commit;

    const resolution = await repoCreateWorkspace(
      sidecar.socket,
      join(dir, "resolution-b"),
      `resolutions/${plan.id}`,
      plan.ours,
    );
    const custom = '{"owner":"main+agent-B","resolved":true}';
    const resolutionHead = await runPi(resolution, "shared.json", custom);
    assert.notEqual(resolutionHead, plan.ours);
    const resolved = await repoMergeResolveWorkspace(
      sidecar.socket,
      plan.id,
      "/shared.json",
      resolution,
    );
    assert.equal(resolved.status, "ready");
    assert.equal(resolved.conflicts[0].resolution, "custom");
    const final = await repoFanInContinue(sidecar.socket, integration, operation);
    assert.equal(final.status, "Complete");
    const mergeB = final.steps[1].status.Integrated.commit;

    await repoAttachStaleRoot(sidecar.socket, main);
    await repoRefresh(sidecar.socket, main);
    assert.equal(await readFile(join(mainRoot, "shared.json"), "utf8"), custom);
    assert.equal(await readFile(join(mainRoot, "notes/a.md"), "utf8"), "from agent A");
    assert.equal(await readFile(join(mainRoot, "notes/c.md"), "utf8"), "from agent C");
    const commits = new Map();
    for (const [id, head] of [[mergeA, headA], [mergeC, headC], [mergeB, headB]]) {
      commits.set(id, (await repoShow(sidecar.socket, id)).commit.commit);
    }
    assert.deepEqual(commits.get(mergeA).parents, [parent, headA]);
    assert.deepEqual(commits.get(mergeC).parents, [mergeA, headC]);
    assert.deepEqual(commits.get(mergeB).parents, [mergeC, headB]);
    const resolutionCommit = (await repoShow(sidecar.socket, resolutionHead)).commit.commit;
    assert.equal(resolutionCommit.task_id, "pi");
    assert.ok(resolutionCommit.agent_id.length > 0);
  } finally {
    if (previous.socket === undefined) delete process.env.AGENTVFS_SOCK;
    else process.env.AGENTVFS_SOCK = previous.socket;
    if (previous.backend === undefined) delete process.env.AGENTVFS_BACKEND;
    else process.env.AGENTVFS_BACKEND = previous.backend;
    if (previous.root === undefined) delete process.env.PI_AGENTVFS_WORKSPACE_ROOT;
    else process.env.PI_AGENTVFS_WORKSPACE_ROOT = previous.root;
    await sidecar.stop();
    await rm(dir, { recursive: true, force: true });
  }
});
