import { createContext, useCallback, useContext, useEffect, useMemo, useState } from "react";
import { useSearchParams } from "react-router-dom";
import { api, type WorkspaceDetail, type WorkspaceSummary } from "@/lib/api";
import { toast } from "@/hooks/use-toast";

interface WorkspaceContextValue {
  workspaces: WorkspaceSummary[];
  currentName: string | null;
  current: WorkspaceDetail | null;
  meta: { mock: boolean; root: string; bin: string } | null;
  loading: boolean;
  setCurrentName: (name: string | null) => void;
  refreshList: () => Promise<void>;
  refreshCurrent: () => Promise<void>;
  start: () => Promise<void>;
  stop: () => Promise<void>;
  checkpoint: (label: string) => Promise<void>;
  rollback: (target: string) => Promise<void>;
  fork: (from?: string) => Promise<{ name: string; from: string } | null>;
}

const WorkspaceContext = createContext<WorkspaceContextValue | null>(null);

export function WorkspaceProvider({ children }: { children: React.ReactNode }) {
  const [params, setParams] = useSearchParams();
  const currentName = params.get("ws");
  const [workspaces, setWorkspaces] = useState<WorkspaceSummary[]>([]);
  const [current, setCurrent] = useState<WorkspaceDetail | null>(null);
  const [meta, setMeta] = useState<{ mock: boolean; root: string; bin: string } | null>(null);
  const [loading, setLoading] = useState(true);

  const setCurrentName = useCallback(
    (name: string | null) => {
      setParams((prev) => {
        const next = new URLSearchParams(prev);
        if (name) next.set("ws", name);
        else next.delete("ws");
        return next;
      });
    },
    [setParams],
  );

  const refreshList = useCallback(async () => {
    const list = await api.workspaces();
    setWorkspaces(list);
  }, []);

  const refreshCurrent = useCallback(async () => {
    if (!currentName) {
      setCurrent(null);
      return;
    }
    const detail = await api.workspace(currentName);
    setCurrent(detail);
  }, [currentName]);

  useEffect(() => {
    (async () => {
      try {
        setMeta(await api.meta());
        await refreshList();
      } catch (e) {
        toast({
          title: "Failed to load workspaces",
          description: e instanceof Error ? e.message : String(e),
          variant: "destructive",
        });
      } finally {
        setLoading(false);
      }
    })();
  }, [refreshList]);

  useEffect(() => {
    if (!currentName) {
      setCurrent(null);
      return;
    }
    refreshCurrent().catch((e) => {
      toast({
        title: "Failed to load workspace",
        description: e instanceof Error ? e.message : String(e),
        variant: "destructive",
      });
    });
  }, [currentName, refreshCurrent]);

  const start = useCallback(async () => {
    if (!currentName) return;
    const detail = await api.start(currentName);
    setCurrent(detail);
    await refreshList();
    toast({ title: "Started", description: currentName });
  }, [currentName, refreshList]);

  const stop = useCallback(async () => {
    if (!currentName) return;
    const detail = await api.stop(currentName);
    setCurrent(detail);
    await refreshList();
    toast({ title: "Stopped", description: currentName });
  }, [currentName, refreshList]);

  const checkpoint = useCallback(
    async (label: string) => {
      if (!currentName) return;
      const r = await api.checkpoint(currentName, label);
      await refreshCurrent();
      toast({
        title: "Checkpoint created",
        description: `${r.label} → ${r.hash.slice(0, 12)}…`,
      });
    },
    [currentName, refreshCurrent],
  );

  const rollback = useCallback(
    async (target: string) => {
      if (!currentName) return;
      const r = await api.rollback(currentName, target);
      await refreshCurrent();
      toast({
        title: "Rolled back",
        description: r.hash.slice(0, 16),
      });
    },
    [currentName, refreshCurrent],
  );

  const fork = useCallback(
    async (from?: string) => {
      if (!currentName) return null;
      const src = (from || current?.fields.branch || "main").trim();
      const stamp = new Date().toISOString().slice(0, 19).replace(/[:T]/g, "-");
      let name = `fork-${stamp}`;
      try {
        await api.branchCreate(currentName, name, src);
      } catch (e) {
        const msg = e instanceof Error ? e.message : String(e);
        if (!/exists|already/i.test(msg)) throw e;
        name = `fork-${stamp}-${Date.now().toString(36)}`;
        await api.branchCreate(currentName, name, src);
      }
      await refreshCurrent();
      toast({
        title: "Forked",
        description: `${src} → ${name}`,
      });
      return { name, from: src };
    },
    [currentName, current?.fields.branch, refreshCurrent],
  );

  const value = useMemo(
    () => ({
      workspaces,
      currentName,
      current,
      meta,
      loading,
      setCurrentName,
      refreshList,
      refreshCurrent,
      start,
      stop,
      checkpoint,
      rollback,
      fork,
    }),
    [
      workspaces,
      currentName,
      current,
      meta,
      loading,
      setCurrentName,
      refreshList,
      refreshCurrent,
      start,
      stop,
      checkpoint,
      rollback,
      fork,
    ],
  );

  return (
    <WorkspaceContext.Provider value={value}>{children}</WorkspaceContext.Provider>
  );
}

export function useWorkspace() {
  const ctx = useContext(WorkspaceContext);
  if (!ctx) throw new Error("useWorkspace outside provider");
  return ctx;
}
