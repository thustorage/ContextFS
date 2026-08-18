import { useCallback, useEffect, useState } from "react";
import {
  api,
  type DaemonInfo,
  type GcResult,
  type MemoryStats,
  type TelemetryStatus,
} from "@/lib/api";
import { useWorkspace } from "@/hooks/use-workspace";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { formatBytes, formatKb, shortHash } from "@/lib/utils";
import { toast } from "@/hooks/use-toast";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";

function Card({
  label,
  value,
  hint,
}: {
  label: string;
  value: string;
  hint?: string;
}) {
  return (
    <div className="rounded-md border bg-card/40 p-3">
      <div className="text-xs text-muted-foreground">{label}</div>
      <div className="mt-1 truncate font-mono text-lg font-semibold" title={value}>
        {value}
      </div>
      {hint && <div className="mt-0.5 text-[11px] text-muted-foreground">{hint}</div>}
    </div>
  );
}

export function StatusPage() {
  const { currentName, current, meta } = useWorkspace();
  const [daemon, setDaemon] = useState<DaemonInfo | null>(null);
  const [memory, setMemory] = useState<MemoryStats | null>(null);
  const [telemetry, setTelemetry] = useState<TelemetryStatus | null>(null);
  const [gc, setGc] = useState<GcResult | null>(null);
  const [dryRun, setDryRun] = useState(true);
  const [keepLast, setKeepLast] = useState("3");
  const [keepLabels, setKeepLabels] = useState("");
  const [busy, setBusy] = useState(false);
  const [confirmSweep, setConfirmSweep] = useState(false);

  const running = current?.status === "started";

  const load = useCallback(async () => {
    if (!currentName || !running) {
      setDaemon(null);
      setMemory(null);
      setTelemetry(null);
      return;
    }
    const [d, m, t] = await Promise.allSettled([
      api.daemon(currentName),
      api.memory(currentName),
      api.telemetry(currentName),
    ]);
    setDaemon(d.status === "fulfilled" ? d.value : null);
    setMemory(m.status === "fulfilled" ? m.value : null);
    setTelemetry(t.status === "fulfilled" ? t.value : null);
    if (d.status === "rejected" || m.status === "rejected" || t.status === "rejected") {
      const first = [d, m, t].find((x) => x.status === "rejected") as PromiseRejectedResult;
      toast({
        title: "Some status probes failed",
        description: first.reason instanceof Error ? first.reason.message : String(first.reason),
        variant: "destructive",
      });
    }
  }, [currentName, running]);

  useEffect(() => {
    load();
  }, [load]);

  const runGc = async (forceSweep: boolean) => {
    if (!currentName) return;
    setBusy(true);
    try {
      const labels = keepLabels
        .split(",")
        .map((s) => s.trim())
        .filter(Boolean);
      const keep = Number(keepLast);
      const result = await api.gc(currentName, {
        dryRun: !forceSweep && dryRun,
        keepLast: Number.isFinite(keep) && keep > 0 ? keep : undefined,
        keepLabels: labels.length ? labels : undefined,
      });
      setGc(result);
      toast({
        title: result.dry_run ? "GC dry-run" : "GC sweep complete",
        description: result.dry_run
          ? `Would mark ${result.marked_objects ?? 0} objects`
          : `Swept ${result.swept_objects ?? 0} objects (${formatBytes(result.swept_bytes)})`,
      });
    } catch (e) {
      toast({
        title: "GC failed",
        description: e instanceof Error ? e.message : String(e),
        variant: "destructive",
      });
    } finally {
      setBusy(false);
      setConfirmSweep(false);
    }
  };

  if (!currentName) {
    return <p className="text-sm text-muted-foreground">Select a workspace first.</p>;
  }

  const rss = memory?.rss_kb ?? memory?.daemon_rss_kb;

  return (
    <div className="space-y-6">
      <div className="flex items-center justify-between">
        <div>
          <h2 className="text-lg font-semibold">Status</h2>
          <p className="text-sm text-muted-foreground">
            Daemon, memory, telemetry, and GC for <strong>{currentName}</strong>
            {meta?.mock ? " (mock)" : ""}.
          </p>
        </div>
        <Button variant="outline" size="sm" onClick={load} disabled={!running}>
          Refresh
        </Button>
      </div>

      {!running && (
        <p className="text-sm text-muted-foreground">
          Start the workspace to query the control socket.
        </p>
      )}

      <div className="grid gap-3 sm:grid-cols-2 lg:grid-cols-4">
        <Card label="Workspace" value={current?.status ?? "—"} hint={currentName} />
        <Card
          label="Branch"
          value={daemon?.branch || current?.fields.branch || "—"}
          hint={daemon?.commit ? shortHash(daemon.commit, 12) : undefined}
        />
        <Card label="RSS" value={formatKb(rss)} hint="stats.memory" />
        <Card
          label="Dirty buffers"
          value={
            memory?.write_buffers
              ? `${memory.write_buffers.count} / ${formatBytes(memory.write_buffers.dirty_bytes)}`
              : "—"
          }
        />
        <Card
          label="eBPF"
          value={daemon?.ebpf_available ? "available" : "no"}
          hint={daemon?.version ? `ctl ${daemon.version}` : undefined}
        />
        <Card
          label="Policy"
          value={daemon?.policy_version != null ? String(daemon.policy_version) : "—"}
          hint={daemon?.bootstrap_pending ? "bootstrap pending" : undefined}
        />
        <Card
          label="Session"
          value={daemon?.session_active ? "active" : "idle"}
        />
        <Card
          label="Telemetry drops"
          value={String(daemon?.telemetry_drops_total ?? 0)}
        />
      </div>

      <section className="space-y-2">
        <h3 className="text-sm font-semibold">Per-branch memory</h3>
        <div className="overflow-hidden rounded-md border">
          <table className="w-full text-sm">
            <thead className="bg-muted/50 text-left text-muted-foreground">
              <tr>
                <th className="px-3 py-2 font-medium">Branch</th>
                <th className="px-3 py-2 font-medium">Base entries</th>
                <th className="px-3 py-2 font-medium">Shared by</th>
                <th className="px-3 py-2 font-medium">Delta</th>
                <th className="px-3 py-2 font-medium">Tombstones</th>
              </tr>
            </thead>
            <tbody>
              {(memory?.branches ?? []).length === 0 && (
                <tr>
                  <td colSpan={5} className="px-3 py-6 text-center text-muted-foreground">
                    {running ? "No branch stats yet." : "Workspace stopped."}
                  </td>
                </tr>
              )}
              {(memory?.branches ?? []).map((b) => (
                <tr key={b.name} className="border-t">
                  <td className="px-3 py-2 font-medium">{b.name}</td>
                  <td className="px-3 py-2">{b.base_entries}</td>
                  <td className="px-3 py-2">{b.base_shared_by}</td>
                  <td className="px-3 py-2">{b.delta_entries}</td>
                  <td className="px-3 py-2">{b.delta_tombstones}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      </section>

      <section className="space-y-2">
        <h3 className="text-sm font-semibold">Telemetry backends</h3>
        {(telemetry?.backends ?? []).length === 0 ? (
          <p className="text-sm text-muted-foreground">No telemetry backends attached.</p>
        ) : (
          <div className="overflow-hidden rounded-md border">
            <table className="w-full text-sm">
              <thead className="bg-muted/50 text-left text-muted-foreground">
                <tr>
                  <th className="px-3 py-2 font-medium">Name</th>
                  <th className="px-3 py-2 font-medium">Status</th>
                  <th className="px-3 py-2 font-medium">Started</th>
                  <th className="px-3 py-2 font-medium">Ops</th>
                </tr>
              </thead>
              <tbody>
                {telemetry!.backends.map((b) => (
                  <tr key={b.name} className="border-t">
                    <td className="px-3 py-2 font-medium">{b.name}</td>
                    <td className="px-3 py-2">{b.status ?? "—"}</td>
                    <td className="px-3 py-2">{b.started ? "yes" : "no"}</td>
                    <td className="px-3 py-2">{b.supported_ops ?? "—"}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
      </section>

      <section className="space-y-3 rounded-md border p-4">
        <div>
          <h3 className="text-sm font-semibold">Garbage collection</h3>
          <p className="text-xs text-muted-foreground">
            Dry-run first. A real sweep deletes unreachable CAS objects — confirm before running.
          </p>
        </div>
        <div className="grid gap-3 sm:grid-cols-3">
          <label className="flex items-center gap-2 text-sm">
            <input
              type="checkbox"
              checked={dryRun}
              onChange={(e) => setDryRun(e.target.checked)}
            />
            Dry-run
          </label>
          <div className="space-y-1">
            <Label htmlFor="keep-last">keep_last</Label>
            <Input
              id="keep-last"
              value={keepLast}
              onChange={(e) => setKeepLast(e.target.value)}
              placeholder="3"
            />
          </div>
          <div className="space-y-1">
            <Label htmlFor="keep-labels">keep_label (comma-separated)</Label>
            <Input
              id="keep-labels"
              value={keepLabels}
              onChange={(e) => setKeepLabels(e.target.value)}
              placeholder="pin,release"
            />
          </div>
        </div>
        <Button
          size="sm"
          variant={dryRun ? "secondary" : "destructive"}
          disabled={!running || busy}
          onClick={() => {
            if (dryRun) runGc(false);
            else setConfirmSweep(true);
          }}
        >
          {dryRun ? "Run dry-run" : "Sweep unreachable objects"}
        </Button>
        {gc && (
          <pre className="overflow-auto rounded-md bg-muted/30 p-3 font-mono text-xs">
            {JSON.stringify(gc, null, 2)}
          </pre>
        )}
      </section>

      <section className="space-y-2">
        <h3 className="text-sm font-semibold">Workspace fields</h3>
        <div className="flex items-center gap-2">
          {current && <Badge variant="secondary">{current.status}</Badge>}
        </div>
        <pre className="overflow-auto rounded-md border bg-muted/30 p-4 font-mono text-xs leading-relaxed">
          {current
            ? JSON.stringify({ ...current.fields, daemon }, null, 2)
            : "// loading or unavailable"}
        </pre>
      </section>

      <Dialog open={confirmSweep} onOpenChange={setConfirmSweep}>
        <DialogContent>
          <DialogHeader>
            <DialogTitle>Confirm GC sweep</DialogTitle>
            <DialogDescription>
              This deletes unreachable objects from the store. Dry-run is off. Continue?
            </DialogDescription>
          </DialogHeader>
          <DialogFooter>
            <Button variant="outline" onClick={() => setConfirmSweep(false)}>
              Cancel
            </Button>
            <Button variant="destructive" disabled={busy} onClick={() => runGc(true)}>
              Sweep now
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </div>
  );
}
