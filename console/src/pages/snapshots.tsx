import { useCallback, useEffect, useState } from "react";
import { api, type SnapshotEntry } from "@/lib/api";
import { useWorkspace } from "@/hooks/use-workspace";
import { Button } from "@/components/ui/button";
import { Badge } from "@/components/ui/badge";
import { shortHash } from "@/lib/utils";
import { toast } from "@/hooks/use-toast";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";

export function SnapshotsPage() {
  const { currentName, current, rollback } = useWorkspace();
  const [items, setItems] = useState<SnapshotEntry[]>([]);
  const [pending, setPending] = useState<SnapshotEntry | null>(null);
  const [busy, setBusy] = useState(false);

  const load = useCallback(async () => {
    if (!currentName) {
      setItems([]);
      return;
    }
    try {
      setItems(await api.snapshots(currentName));
    } catch (e) {
      toast({
        title: "Failed to load snapshots",
        description: e instanceof Error ? e.message : String(e),
        variant: "destructive",
      });
    }
  }, [currentName, current?.fields.head]);

  useEffect(() => {
    load();
  }, [load]);

  if (!currentName) {
    return (
      <p className="text-sm text-muted-foreground">Select a workspace first.</p>
    );
  }

  return (
    <div className="space-y-4">
      <div className="flex items-center justify-between">
        <div>
          <h2 className="text-lg font-semibold">Snapshots</h2>
          <p className="text-sm text-muted-foreground">
            First-parent checkpoint history from AgentVFS for{" "}
            <strong>{currentName}</strong>.
          </p>
        </div>
        <Button variant="outline" size="sm" onClick={load}>
          Refresh
        </Button>
      </div>
      <div className="overflow-hidden rounded-md border">
        <table className="w-full text-sm">
          <thead className="bg-muted/50 text-left text-muted-foreground">
            <tr>
              <th className="px-3 py-2 font-medium">Label</th>
              <th className="px-3 py-2 font-medium">Hash</th>
              <th className="px-3 py-2 font-medium">When</th>
              <th className="px-3 py-2 font-medium">Actions</th>
            </tr>
          </thead>
          <tbody>
            {items.length === 0 && (
              <tr>
                <td colSpan={4} className="px-3 py-8 text-center text-muted-foreground">
                  No checkpoints in this workspace yet.
                </td>
              </tr>
            )}
            {items.map((s) => {
              const isHead = current?.fields.head === s.hash;
              return (
              <tr key={`${s.hash}-${s.at}`} className="border-t">
                <td className="px-3 py-2 font-medium">
                  {s.label || "(unlabeled)"}
                  {isHead && (
                    <Badge variant="success" className="ml-2">
                      HEAD
                    </Badge>
                  )}
                </td>
                <td className="px-3 py-2 font-mono text-xs">
                  <Badge variant="outline">{shortHash(s.hash, 12)}</Badge>
                </td>
                <td className="px-3 py-2 text-muted-foreground">{s.at}</td>
                <td className="px-3 py-2">
                  <Button
                    size="sm"
                    variant="destructive"
                    disabled={current?.status !== "started" || busy || isHead}
                    onClick={() => setPending(s)}
                  >
                    Rollback to this
                  </Button>
                </td>
              </tr>
              );
            })}
          </tbody>
        </table>
      </div>

      <Dialog open={!!pending} onOpenChange={(o) => !o && setPending(null)}>
        <DialogContent>
          <DialogHeader>
            <DialogTitle>Confirm rollback</DialogTitle>
            <DialogDescription>
              Roll back to <strong>{pending?.label}</strong> (
              {shortHash(pending?.hash ?? "", 12)}). Uncheckpointed changes will be lost.
            </DialogDescription>
          </DialogHeader>
          <DialogFooter>
            <Button variant="outline" onClick={() => setPending(null)}>
              Cancel
            </Button>
            <Button
              variant="destructive"
              disabled={busy}
              onClick={async () => {
                if (!pending) return;
                setBusy(true);
                try {
                  await rollback(pending.hash || pending.label);
                  setPending(null);
                  await load();
                } catch (e) {
                  toast({
                    title: "Rollback failed",
                    description: e instanceof Error ? e.message : String(e),
                    variant: "destructive",
                  });
                } finally {
                  setBusy(false);
                }
              }}
            >
              Confirm rollback
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </div>
  );
}
