import { useCallback, useEffect, useState } from "react";
import { ChevronRight, File, Folder, FolderOpen, Search } from "lucide-react";
import { api, type FileContent, type FsEntry } from "@/lib/api";
import { useWorkspace } from "@/hooks/use-workspace";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { cn } from "@/lib/utils";
import { toast } from "@/hooks/use-toast";

export function FilesPage() {
  const { currentName, current } = useWorkspace();
  const [dir, setDir] = useState(".");
  const [entries, setEntries] = useState<FsEntry[]>([]);
  const [selected, setSelected] = useState<string | null>(null);
  const [file, setFile] = useState<FileContent | null>(null);
  const [draft, setDraft] = useState("");
  const [query, setQuery] = useState("");
  const [searching, setSearching] = useState(false);
  const [loading, setLoading] = useState(false);
  const [saving, setSaving] = useState(false);

  const loadDir = useCallback(
    async (path: string) => {
      if (!currentName) return;
      setLoading(true);
      setQuery("");
      setSearching(false);
      try {
        const list = await api.fs(currentName, path);
        setDir(path);
        setEntries(list);
      } catch (e) {
        toast({
          title: "Failed to list directory",
          description: e instanceof Error ? e.message : String(e),
          variant: "destructive",
        });
      } finally {
        setLoading(false);
      }
    },
    [currentName],
  );

  useEffect(() => {
    setSelected(null);
    setFile(null);
    setDraft("");
    setDir(".");
    setQuery("");
    if (currentName && current?.status === "started") {
      loadDir(".");
    } else {
      setEntries([]);
    }
  }, [currentName, current?.status, loadDir]);

  const openFile = async (path: string) => {
    if (!currentName) return;
    setSelected(path);
    try {
      const next = await api.file(currentName, path);
      setFile(next);
      setDraft(next.binary ? "" : next.content);
    } catch (e) {
      setFile(null);
      setDraft("");
      toast({
        title: "Failed to read file",
        description: e instanceof Error ? e.message : String(e),
        variant: "destructive",
      });
    }
  };

  const runSearch = async (q: string) => {
    if (!currentName) return;
    const trimmed = q.trim();
    if (!trimmed) {
      setSearching(false);
      loadDir(dir);
      return;
    }
    setLoading(true);
    setSearching(true);
    try {
      setEntries(await api.search(currentName, trimmed));
    } catch (e) {
      toast({
        title: "Search failed",
        description: e instanceof Error ? e.message : String(e),
        variant: "destructive",
      });
    } finally {
      setLoading(false);
    }
  };

  const save = async () => {
    if (!currentName || !selected || !file || file.binary) return;
    setSaving(true);
    try {
      await api.writeFile(currentName, selected, draft);
      setFile({ ...file, content: draft });
      toast({ title: "Saved", description: selected });
    } catch (e) {
      toast({
        title: "Save failed",
        description: e instanceof Error ? e.message : String(e),
        variant: "destructive",
      });
    } finally {
      setSaving(false);
    }
  };

  const crumbs = dir === "." ? [] : dir.split("/").filter(Boolean);
  const dirty = !!file && !file.binary && draft !== file.content;
  const image = !!file?.binary && file.mime.startsWith("image/");

  if (!currentName) {
    return (
      <p className="text-sm text-muted-foreground">
        Select a workspace from Workspaces first.
      </p>
    );
  }

  if (current && current.status !== "started") {
    return (
      <div className="space-y-2 text-sm">
        <p className="text-muted-foreground">
          Workspace <strong>{currentName}</strong> is <code>{current.status}</code>. Start it
          from the toolbar to browse files.
        </p>
      </div>
    );
  }

  return (
    <div className="flex h-[calc(100vh-8rem)] min-h-[320px] gap-3">
      <div className="flex w-80 shrink-0 flex-col overflow-hidden rounded-md border">
        <div className="border-b bg-muted/40 p-2">
          <div className="relative">
            <Search className="pointer-events-none absolute left-2 top-2.5 h-3.5 w-3.5 text-muted-foreground" />
            <Input
              className="h-8 pl-7 text-xs"
              placeholder="Search filenames…"
              value={query}
              onChange={(e) => setQuery(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Enter") runSearch(query);
              }}
            />
          </div>
        </div>
        <div className="flex items-center gap-1 border-b bg-muted/40 px-2 py-1.5 text-xs">
          <Button
            variant="ghost"
            size="sm"
            className="h-7 px-2"
            onClick={() => loadDir(".")}
          >
            root
          </Button>
          {crumbs.map((c, i) => {
            const p = crumbs.slice(0, i + 1).join("/");
            return (
              <span key={p} className="flex items-center gap-1">
                <ChevronRight className="h-3 w-3 text-muted-foreground" />
                <button type="button" className="hover:underline" onClick={() => loadDir(p)}>
                  {c}
                </button>
              </span>
            );
          })}
          {searching && (
            <span className="ml-auto text-muted-foreground">search results</span>
          )}
        </div>
        <div className="min-h-0 flex-1 overflow-auto p-1">
          {loading && <p className="px-2 py-1 text-xs text-muted-foreground">Loading…</p>}
          {!loading && entries.length === 0 && (
            <p className="px-2 py-1 text-xs text-muted-foreground">Empty</p>
          )}
          {entries.map((ent) => (
            <button
              key={ent.path}
              type="button"
              className={cn(
                "flex w-full items-center gap-2 rounded-md px-2 py-1.5 text-left text-sm hover:bg-accent",
                selected === ent.path && "bg-accent",
              )}
              onClick={() => {
                if (ent.type === "dir") loadDir(ent.path);
                else openFile(ent.path);
              }}
            >
              {ent.type === "dir" ? (
                selected === ent.path ? (
                  <FolderOpen className="h-4 w-4 text-amber-600" />
                ) : (
                  <Folder className="h-4 w-4 text-amber-600" />
                )
              ) : (
                <File className="h-4 w-4 text-muted-foreground" />
              )}
              <span className="min-w-0 flex-1 truncate">{ent.name}</span>
              {searching && (
                <span className="truncate text-[10px] text-muted-foreground">{ent.path}</span>
              )}
            </button>
          ))}
        </div>
      </div>
      <div className="flex min-w-0 flex-1 flex-col overflow-hidden rounded-md border">
        <div className="flex items-center justify-between gap-2 border-b bg-muted/40 px-3 py-1.5 text-xs text-muted-foreground">
          <span className="truncate">{selected ?? "Select a file to preview"}</span>
          {file && !file.binary && (
            <Button size="sm" className="h-7" disabled={!dirty || saving} onClick={save}>
              {saving ? "Saving…" : dirty ? "Save" : "Saved"}
            </Button>
          )}
        </div>
        {image && file && (
          <div className="flex min-h-0 flex-1 items-center justify-center overflow-auto p-4">
            <img
              alt={selected ?? "preview"}
              className="max-h-full max-w-full rounded border bg-muted/20"
              src={`data:${file.mime};base64,${file.content}`}
            />
          </div>
        )}
        {file?.binary && !image && (
          <p className="p-3 text-sm text-muted-foreground">
            Binary file ({file.mime}, {file.encoding}). Preview is limited to images.
          </p>
        )}
        {file && !file.binary && (
          <textarea
            className="min-h-0 flex-1 resize-none bg-transparent p-3 font-mono text-xs leading-relaxed outline-none"
            value={draft}
            onChange={(e) => setDraft(e.target.value)}
            spellCheck={false}
          />
        )}
        {!file && (
          <pre className="min-h-0 flex-1 overflow-auto p-3 font-mono text-xs leading-relaxed text-muted-foreground">
            {"// no file selected"}
          </pre>
        )}
      </div>
    </div>
  );
}
