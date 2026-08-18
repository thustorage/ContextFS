import { Link } from "react-router-dom";
import { useWorkspace } from "@/hooks/use-workspace";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";

function statusVariant(status: string) {
  if (status === "started") return "success" as const;
  if (status === "stale") return "warning" as const;
  return "muted" as const;
}

export function WorkspacesPage() {
  const { workspaces, loading, setCurrentName, currentName, refreshList } = useWorkspace();

  if (loading) {
    return <p className="text-sm text-muted-foreground">Loading workspaces…</p>;
  }

  return (
    <div className="space-y-4">
      <div className="flex items-center justify-between">
        <div>
          <h2 className="text-lg font-semibold">Workspaces</h2>
          <p className="text-sm text-muted-foreground">
            Select a workspace to browse files, branches, checkpoints, and status.
          </p>
        </div>
        <Button variant="outline" size="sm" onClick={() => refreshList()}>
          Refresh
        </Button>
      </div>
      <div className="overflow-hidden rounded-md border">
        <table className="w-full text-sm">
          <thead className="bg-muted/50 text-left text-muted-foreground">
            <tr>
              <th className="px-3 py-2 font-medium">Name</th>
              <th className="px-3 py-2 font-medium">Status</th>
              <th className="px-3 py-2 font-medium">Mount</th>
              <th className="px-3 py-2 font-medium">Actions</th>
            </tr>
          </thead>
          <tbody>
            {workspaces.length === 0 && (
              <tr>
                <td colSpan={4} className="px-3 py-8 text-center text-muted-foreground">
                  No workspaces found. Init one with{" "}
                  <code className="rounded bg-muted px-1">agentvfs workspace init</code> or
                  enable MOCK mode.
                </td>
              </tr>
            )}
            {workspaces.map((ws) => (
              <tr
                key={ws.name}
                className={
                  currentName === ws.name
                    ? "border-t bg-accent/40"
                    : "border-t hover:bg-muted/30"
                }
              >
                <td className="px-3 py-2 font-medium">{ws.name}</td>
                <td className="px-3 py-2">
                  <Badge variant={statusVariant(ws.status)}>{ws.status}</Badge>
                </td>
                <td className="max-w-md truncate px-3 py-2 text-muted-foreground" title={ws.mount}>
                  {ws.mount}
                </td>
                <td className="px-3 py-2">
                  <Button
                    size="sm"
                    variant={currentName === ws.name ? "secondary" : "outline"}
                    asChild
                  >
                    <Link
                      to={`/files?ws=${encodeURIComponent(ws.name)}`}
                      onClick={() => setCurrentName(ws.name)}
                    >
                      Open
                    </Link>
                  </Button>
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </div>
  );
}
