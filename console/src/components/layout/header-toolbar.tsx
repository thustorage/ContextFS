import { useState } from "react";
import { useNavigate } from "react-router-dom";
import { Camera, GitFork, RotateCcw, Play, Square, RefreshCw } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Badge } from "@/components/ui/badge";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { useWorkspace } from "@/hooks/use-workspace";
import { toast } from "@/hooks/use-toast";
import { shortHash } from "@/lib/utils";

function statusVariant(status: string) {
  if (status === "started") return "success" as const;
  if (status === "stale") return "warning" as const;
  return "muted" as const;
}

export function HeaderToolbar() {
  const {
    currentName,
    current,
    start,
    stop,
    checkpoint,
    rollback,
    fork,
    refreshCurrent,
    refreshList,
  } = useWorkspace();
  const navigate = useNavigate();
  const [busy, setBusy] = useState(false);
  const [cpOpen, setCpOpen] = useState(false);
  const [rbOpen, setRbOpen] = useState(false);
  const [label, setLabel] = useState("");
  const [target, setTarget] = useState("");

  const run = async (fn: () => Promise<void>) => {
    setBusy(true);
    try {
      await fn();
    } catch (e) {
      toast({
        title: "Action failed",
        description: e instanceof Error ? e.message : String(e),
        variant: "destructive",
      });
    } finally {
      setBusy(false);
    }
  };

  return (
    <>
      <header className="flex h-14 shrink-0 items-center gap-3 border-b px-4">
        <div className="min-w-0 flex-1">
          <div className="flex items-center gap-2">
            <h1 className="truncate text-sm font-semibold">
              {currentName ?? "No workspace selected"}
            </h1>
            {current && (
              <Badge variant={statusVariant(current.status)}>{current.status}</Badge>
            )}
          </div>
          {current?.mount && (
            <p className="truncate text-xs text-muted-foreground" title={current.mount}>
              {current.mount}
              {current.fields.branch ? ` · ${current.fields.branch}` : ""}
              {current.fields.head ? ` · head ${shortHash(current.fields.head)}` : ""}
            </p>
          )}
        </div>
        <div className="flex items-center gap-2">
          <Button
            variant="ghost"
            size="icon"
            disabled={busy}
            onClick={() =>
              run(async () => {
                await refreshList();
                await refreshCurrent();
              })
            }
            title="Refresh"
          >
            <RefreshCw className="h-4 w-4" />
          </Button>
          {current && current.status !== "started" && (
            <Button
              variant="secondary"
              size="sm"
              disabled={!currentName || busy}
              onClick={() => run(start)}
            >
              <Play className="h-4 w-4" />
              Start
            </Button>
          )}
          {current?.status === "started" && (
            <Button
              variant="secondary"
              size="sm"
              disabled={!currentName || busy}
              onClick={() => run(stop)}
            >
              <Square className="h-4 w-4" />
              Stop
            </Button>
          )}
          <Button
            size="sm"
            variant="secondary"
            disabled={!currentName || current?.status !== "started" || busy}
            onClick={() =>
              run(async () => {
                const r = await fork();
                if (r && currentName) {
                  navigate(`/branches?ws=${encodeURIComponent(currentName)}`);
                }
              })
            }
          >
            <GitFork className="h-4 w-4" />
            Fork
          </Button>
          <Button
            size="sm"
            disabled={!currentName || current?.status !== "started" || busy}
            onClick={() => {
              setLabel(`cp-${new Date().toISOString().slice(0, 19).replace(/[:T]/g, "-")}`);
              setCpOpen(true);
            }}
          >
            <Camera className="h-4 w-4" />
            Checkpoint
          </Button>
          <Button
            variant="destructive"
            size="sm"
            disabled={!currentName || current?.status !== "started" || busy}
            onClick={() => {
              setTarget("");
              setRbOpen(true);
            }}
          >
            <RotateCcw className="h-4 w-4" />
            Rollback
          </Button>
        </div>
      </header>

      <Dialog open={cpOpen} onOpenChange={setCpOpen}>
        <DialogContent>
          <DialogHeader>
            <DialogTitle>Create checkpoint</DialogTitle>
            <DialogDescription>
              Snapshot the working tree and advance the branch ref.
            </DialogDescription>
          </DialogHeader>
          <div className="space-y-2">
            <Label htmlFor="cp-label">Label</Label>
            <Input
              id="cp-label"
              value={label}
              onChange={(e) => setLabel(e.target.value)}
              placeholder="before-refactor"
            />
          </div>
          <DialogFooter>
            <Button variant="outline" onClick={() => setCpOpen(false)}>
              Cancel
            </Button>
            <Button
              disabled={!label.trim() || busy}
              onClick={() =>
                run(async () => {
                  await checkpoint(label.trim());
                  setCpOpen(false);
                })
              }
            >
              Checkpoint
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      <Dialog open={rbOpen} onOpenChange={setRbOpen}>
        <DialogContent>
          <DialogHeader>
            <DialogTitle>Rollback workspace</DialogTitle>
            <DialogDescription>
              Uncheckpointed changes will be discarded (hard-reset semantics). Confirm the
              label or commit hash.
            </DialogDescription>
          </DialogHeader>
          <div className="space-y-2">
            <Label htmlFor="rb-target">Label or hash</Label>
            <Input
              id="rb-target"
              value={target}
              onChange={(e) => setTarget(e.target.value)}
              placeholder="before-refactor or commit hash"
            />
          </div>
          <DialogFooter>
            <Button variant="outline" onClick={() => setRbOpen(false)}>
              Cancel
            </Button>
            <Button
              variant="destructive"
              disabled={!target.trim() || busy}
              onClick={() =>
                run(async () => {
                  await rollback(target.trim());
                  setRbOpen(false);
                })
              }
            >
              Confirm rollback
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </>
  );
}
