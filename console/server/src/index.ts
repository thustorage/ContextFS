import { serve } from "@hono/node-server";
import { Hono } from "hono";
import type { Context } from "hono";
import { cors } from "hono/cors";
import { agentvfsBin, agentvfsCtlBin, defaultWorkspaceRoot, probeAgentvfs } from "./cli.js";
import { LiveBackend } from "./live.js";
import { MockBackend } from "./mock.js";
import type { ConsoleBackend } from "./types.js";

const app = new Hono();
app.use("*", cors());

let backend: ConsoleBackend;
let mock = false;

async function initBackend(): Promise<void> {
  const forceMock = process.env.MOCK === "1" || process.env.MOCK === "true";
  const available = forceMock ? false : await probeAgentvfs();
  if (available) {
    backend = new LiveBackend();
    mock = false;
    console.log(`[agentvfs-console] live mode bin=${agentvfsBin()} ctl=${agentvfsCtlBin()} root=${defaultWorkspaceRoot()}`);
  } else {
    const m = new MockBackend();
    await m.init();
    backend = m;
    mock = true;
    console.log("[agentvfs-console] MOCK mode (set AGENTVFS_BIN or unset MOCK=1 for live)");
  }
}

function err(c: Context, e: unknown, status: 400 | 404 | 500 = 400) {
  const message = e instanceof Error ? e.message : String(e);
  return c.json({ error: message }, status);
}

app.get("/api/meta", (c) =>
  c.json({
    mock,
    root: defaultWorkspaceRoot(),
    bin: agentvfsBin(),
    ctl: agentvfsCtlBin(),
  }),
);

app.get("/api/workspaces", async (c) => {
  try {
    return c.json(await backend.list());
  } catch (e) {
    return err(c, e, 500);
  }
});

app.get("/api/workspaces/:name", async (c) => {
  try {
    return c.json(await backend.status(c.req.param("name")));
  } catch (e) {
    return err(c, e, 404);
  }
});

app.post("/api/workspaces/:name/start", async (c) => {
  try {
    return c.json(await backend.start(c.req.param("name")));
  } catch (e) {
    return err(c, e);
  }
});

app.post("/api/workspaces/:name/stop", async (c) => {
  try {
    return c.json(await backend.stop(c.req.param("name")));
  } catch (e) {
    return err(c, e);
  }
});

app.post("/api/workspaces/:name/checkpoint", async (c) => {
  try {
    const body = await c.req.json<{ label?: string }>();
    const label = (body.label || "").trim();
    if (!label) return c.json({ error: "label required" }, 400);
    return c.json(await backend.checkpoint(c.req.param("name"), label));
  } catch (e) {
    return err(c, e);
  }
});

app.post("/api/workspaces/:name/rollback", async (c) => {
  try {
    const body = await c.req.json<{ target?: string }>();
    const target = (body.target || "").trim();
    if (!target) return c.json({ error: "target required" }, 400);
    return c.json(await backend.rollback(c.req.param("name"), target));
  } catch (e) {
    return err(c, e);
  }
});

app.get("/api/workspaces/:name/snapshots", async (c) => {
  try {
    return c.json(await backend.snapshots(c.req.param("name")));
  } catch (e) {
    return err(c, e);
  }
});

app.get("/api/workspaces/:name/fs", async (c) => {
  try {
    const rel = c.req.query("path") || ".";
    return c.json(await backend.listFs(c.req.param("name"), rel));
  } catch (e) {
    return err(c, e);
  }
});

app.get("/api/workspaces/:name/file", async (c) => {
  try {
    const rel = c.req.query("path");
    if (!rel) return c.json({ error: "path required" }, 400);
    return c.json(await backend.readFile(c.req.param("name"), rel));
  } catch (e) {
    return err(c, e);
  }
});

app.put("/api/workspaces/:name/file", async (c) => {
  try {
    const body = await c.req.json<{ path?: string; content?: string }>();
    const rel = (body.path || "").trim();
    if (!rel) return c.json({ error: "path required" }, 400);
    if (typeof body.content !== "string") {
      return c.json({ error: "content required" }, 400);
    }
    return c.json(await backend.writeFile(c.req.param("name"), rel, body.content));
  } catch (e) {
    return err(c, e);
  }
});

app.get("/api/workspaces/:name/search", async (c) => {
  try {
    const q = c.req.query("q") || "";
    return c.json(await backend.searchFs(c.req.param("name"), q));
  } catch (e) {
    return err(c, e);
  }
});

app.get("/api/workspaces/:name/branches", async (c) => {
  try {
    return c.json(await backend.branches(c.req.param("name")));
  } catch (e) {
    return err(c, e);
  }
});

app.post("/api/workspaces/:name/branches", async (c) => {
  try {
    const body = await c.req.json<{ name?: string; from?: string }>();
    const branch = (body.name || "").trim();
    if (!branch) return c.json({ error: "name required" }, 400);
    return c.json(
      await backend.branchCreate(c.req.param("name"), branch, body.from?.trim() || undefined),
    );
  } catch (e) {
    return err(c, e);
  }
});

app.post("/api/workspaces/:name/branches/merge", async (c) => {
  try {
    const body = await c.req.json<{ source?: string; into?: string; label?: string }>();
    const source = (body.source || "").trim();
    const into = (body.into || "").trim();
    if (!source || !into) return c.json({ error: "source and into required" }, 400);
    return c.json(
      await backend.branchMerge(
        c.req.param("name"),
        source,
        into,
        body.label?.trim() || undefined,
      ),
    );
  } catch (e) {
    return err(c, e);
  }
});

app.delete("/api/workspaces/:name/branches/:branch", async (c) => {
  try {
    await backend.branchDelete(c.req.param("name"), c.req.param("branch"));
    return c.json({ ok: true });
  } catch (e) {
    return err(c, e);
  }
});

app.get("/api/workspaces/:name/daemon", async (c) => {
  try {
    return c.json(await backend.daemonInfo(c.req.param("name")));
  } catch (e) {
    return err(c, e);
  }
});

app.get("/api/workspaces/:name/memory", async (c) => {
  try {
    return c.json(await backend.memoryStats(c.req.param("name")));
  } catch (e) {
    return err(c, e);
  }
});

app.get("/api/workspaces/:name/telemetry", async (c) => {
  try {
    return c.json(await backend.telemetry(c.req.param("name")));
  } catch (e) {
    return err(c, e);
  }
});

app.post("/api/workspaces/:name/gc", async (c) => {
  try {
    const body = await c.req.json<{
      dryRun?: boolean;
      keepLast?: number;
      keepLabels?: string[];
    }>();
    return c.json(
      await backend.gc(c.req.param("name"), {
        dryRun: body.dryRun !== false,
        keepLast: body.keepLast,
        keepLabels: body.keepLabels,
      }),
    );
  } catch (e) {
    return err(c, e);
  }
});

const port = Number(process.env.PORT || 8787);

await initBackend();
serve({ fetch: app.fetch, port }, () => {
  console.log(`[agentvfs-console] API http://127.0.0.1:${port}`);
});
