import { useCallback, useEffect, useState } from "react";
import { api, type BranchInfo } from "@/lib/api";
import { useWorkspace } from "@/hooks/use-workspace";
import { Button } from "@/components/ui/button";
import { Badge } from "@/components/ui/badge";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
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

export function BranchesPage() {
  const { currentName, current, fork } = useWorkspace();
  const [items, setItems] = useState<BranchInfo[]>([]);
  const [busy, setBusy] = useState(false);
  const [createOpen, setCreateOpen] = useState(false);
  const [mergeOpen, setMergeOpen] = useState(false);
  const [deleteTarget, setDeleteTarget] = useState<string | null>(null);
  const [newName, setNewName] = useState("");
  const [from, setFrom] = useState("");
  const [source, setSource] = useState("");
  const [into, setInto] = useState("main");
  const [label, setLabel] = useState("");
  const [conflicts, setConflicts] = useState<string[] | null>(null);

  const currentBranch = current?.fields.branch || "main";

  const load = useCallback(async () => {
    if (!currentName || current?.status !== "started") {
      setItems([]);
      return;
    }
    try {
      setItems(await api.branches(currentName));
    } catch (e) {
      toast({
        title: "Failed to load branches",
        description: e instanceof Error ? e.message : String(e),
        variant: "destructive",
      });
    }
  }, [currentName, current?.status]);

  useEffect(() => {
    load();
  }, [load]);

  if (!currentName) {
    return <p className="text-sm text-muted-foreground">Select a workspace first.</p>;
  }

  if (current && current.status !== "started") {
    return (
      <p className="text-sm text-muted-foreground">
        Workspace <strong>{currentName}</strong> is <code>{current.status}</code>. Start it
        to manage FS branches.
      </p>
    );
  }

  return (
    <div className="space-y-4">
      <div className="flex items-center justify-between">
        <div>
          <h2 className="text-lg font-semibold">Branches</h2>
          <p className="text-sm text-muted-foreground">
            Same-host filesystem branches via <code>agentvfs-ctl branch</code>. Current:{" "}
            <strong>{currentBranch}</strong>
          </p>
        </div>
        <div className="flex gap-2">
          <Button variant="outline" size="sm" onClick={load}>
            Refresh
          </Button>
          <Button
            size="sm"
            variant="secondary"
            onClick={() => {
              setSource(items.find((b) => b.name !== "main")?.name || "");
              setInto("main");
              setLabel("");
              setConflicts(null);
              setMergeOpen(true);
            }}
          >
            Merge
          </Button>
          <Button
            size="sm"
            variant="outline"
            onClick={() => {
              setNewName("");
              setFrom(currentBranch);
              setCreateOpen(true);
            }}
          >
            New branch
          </Button>
          <Button
            size="sm"
            disabled={busy}
            onClick={async () => {
              setBusy(true);
              try {
                await fork(currentBranch);
                await load();
              } catch (e) {
                toast({
                  title: "Fork failed",
                  description: e instanceof Error ? e.message : String(e),
                  variant: "destructive",
                });
              } finally {
                setBusy(false);
              }
            }}
          >
            Fork
          </Button>
        </div>
      </div>

      {conflicts && conflicts.length > 0 && (
        <div className="rounded-md border border-amber-300 bg-amber-50 p-3 text-sm">
          <div className="font-medium text-amber-800">Merge conflicts</div>
          <ul className="mt-1 list-disc pl-5 font-mono text-xs">
            {conflicts.map((p) => (
              <li key={p}>{p}</li>
            ))}
          </ul>
        </div>
      )}

      <div className="overflow-hidden rounded-md border">
        <table className="w-full text-sm">
          <thead className="bg-muted/50 text-left text-muted-foreground">
            <tr>
              <th className="px-3 py-2 font-medium">Name</th>
              <th className="px-3 py-2 font-medium">ID</th>
              <th className="px-3 py-2 font-medium">Commit</th>
              <th className="px-3 py-2 font-medium">Actions</th>
            </tr>
          </thead>
          <tbody>
            {items.length === 0 && (
              <tr>
                <td colSpan={4} className="px-3 py-8 text-center text-muted-foreground">
                  No branches (daemon may be down).
                </td>
              </tr>
            )}
            {items.map((b) => {
              const isCurrent = b.name === currentBranch;
              return (
                <tr key={b.name} className="border-t">
                  <td className="px-3 py-2 font-medium">
                    {b.name}
                    {isCurrent && (
                      <Badge variant="success" className="ml-2">
                        current
                      </Badge>
                    )}
                  </td>
                  <td className="px-3 py-2 text-muted-foreground">{b.branch_id}</td>
                  <td className="px-3 py-2 font-mono text-xs">
                    <Badge variant="outline">{shortHash(b.commit, 12)}</Badge>
                  </td>
                  <td className="px-3 py-2">
                    <div className="flex gap-2">
                      <Button
                        size="sm"
                        variant="outline"
                        disabled={busy}
                        onClick={async () => {
                          setBusy(true);
                          try {
                            await fork(b.name);
                            await load();
                          } catch (e) {
                            toast({
                              title: "Fork failed",
                              description: e instanceof Error ? e.message : String(e),
                              variant: "destructive",
                            });
                          } finally {
                            setBusy(false);
                          }
                        }}
                      >
                        Fork
                      </Button>
                      <Button
                        size="sm"
                        variant="destructive"
                        disabled={busy || isCurrent || b.name === "main"}
                        onClick={() => setDeleteTarget(b.name)}
                      >
                        Delete
                      </Button>
                    </div>
                  </td>
                </tr>
              );
            })}
          </tbody>
        </table>
      </div>

      <Dialog open={createOpen} onOpenChange={setCreateOpen}>
        <DialogContent>
          <DialogHeader>
            <DialogTitle>Create branch</DialogTitle>
            <DialogDescription>
              Fork a filesystem branch from an existing one (CoW, same host).
            </DialogDescription>
          </DialogHeader>
          <div className="space-y-3">
            <div className="space-y-2">
              <Label htmlFor="br-name">Name</Label>
              <Input
                id="br-name"
                value={newName}
                onChange={(e) => setNewName(e.target.value)}
                placeholder="experiment-2"
              />
            </div>
            <div className="space-y-2">
              <Label htmlFor="br-from">From</Label>
              <Input
                id="br-from"
                value={from}
                onChange={(e) => setFrom(e.target.value)}
                placeholder="main"
              />
            </div>
          </div>
          <DialogFooter>
            <Button variant="outline" onClick={() => setCreateOpen(false)}>
              Cancel
            </Button>
            <Button
              disabled={!newName.trim() || busy}
              onClick={async () => {
                if (!currentName) return;
                setBusy(true);
                try {
                  await api.branchCreate(currentName, newName.trim(), from.trim() || undefined);
                  toast({ title: "Branch created", description: newName.trim() });
                  setCreateOpen(false);
                  await load();
                } catch (e) {
                  toast({
                    title: "Create failed",
                    description: e instanceof Error ? e.message : String(e),
                    variant: "destructive",
                  });
                } finally {
                  setBusy(false);
                }
              }}
            >
              Create
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      <Dialog open={mergeOpen} onOpenChange={setMergeOpen}>
        <DialogContent>
          <DialogHeader>
            <DialogTitle>Merge branches</DialogTitle>
            <DialogDescription>
              Merge <em>source</em> into <em>target</em>. Conflicts are listed, not auto-resolved.
            </DialogDescription>
          </DialogHeader>
          <div className="space-y-3">
            <div className="space-y-2">
              <Label htmlFor="mg-src">Source</Label>
              <Input
                id="mg-src"
                value={source}
                onChange={(e) => setSource(e.target.value)}
                placeholder="experiment"
              />
            </div>
            <div className="space-y-2">
              <Label htmlFor="mg-into">Into</Label>
              <Input id="mg-into" value={into} onChange={(e) => setInto(e.target.value)} />
            </div>
            <div className="space-y-2">
              <Label htmlFor="mg-label">Checkpoint label (optional)</Label>
              <Input
                id="mg-label"
                value={label}
                onChange={(e) => setLabel(e.target.value)}
                placeholder="merge-experiment"
              />
            </div>
          </div>
          <DialogFooter>
            <Button variant="outline" onClick={() => setMergeOpen(false)}>
              Cancel
            </Button>
            <Button
              disabled={!source.trim() || !into.trim() || busy}
              onClick={async () => {
                if (!currentName) return;
                setBusy(true);
                try {
                  const r = await api.branchMerge(
                    currentName,
                    source.trim(),
                    into.trim(),
                    label.trim() || undefined,
                  );
                  if (r.conflicts?.length) {
                    setConflicts(r.conflicts);
                    toast({
                      title: "Merge conflicts",
                      description: r.conflicts.join(", "),
                      variant: "destructive",
                    });
                  } else {
                    setConflicts(null);
                    toast({
                      title: "Merged",
                      description: r.commit ? shortHash(r.commit, 12) : `${source} → ${into}`,
                    });
                    setMergeOpen(false);
                    await load();
                  }
                } catch (e) {
                  toast({
                    title: "Merge failed",
                    description: e instanceof Error ? e.message : String(e),
                    variant: "destructive",
                  });
                } finally {
                  setBusy(false);
                }
              }}
            >
              Merge
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      <Dialog open={!!deleteTarget} onOpenChange={(o) => !o && setDeleteTarget(null)}>
        <DialogContent>
          <DialogHeader>
            <DialogTitle>Delete branch</DialogTitle>
            <DialogDescription>
              Delete <strong>{deleteTarget}</strong>? This does not remove the current branch.
            </DialogDescription>
          </DialogHeader>
          <DialogFooter>
            <Button variant="outline" onClick={() => setDeleteTarget(null)}>
              Cancel
            </Button>
            <Button
              variant="destructive"
              disabled={busy}
              onClick={async () => {
                if (!currentName || !deleteTarget) return;
                setBusy(true);
                try {
                  await api.branchDelete(currentName, deleteTarget);
                  toast({ title: "Branch deleted", description: deleteTarget });
                  setDeleteTarget(null);
                  await load();
                } catch (e) {
                  toast({
                    title: "Delete failed",
                    description: e instanceof Error ? e.message : String(e),
                    variant: "destructive",
                  });
                } finally {
                  setBusy(false);
                }
              }}
            >
              Delete
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </div>
  );
}
