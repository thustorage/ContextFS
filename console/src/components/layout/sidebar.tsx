import { NavLink } from "react-router-dom";
import { Activity, FolderTree, GitBranch, HardDrive, History } from "lucide-react";
import { cn } from "@/lib/utils";
import { useWorkspace } from "@/hooks/use-workspace";
import { Badge } from "@/components/ui/badge";

const links = [
  { to: "/", label: "Workspaces", icon: HardDrive, end: true },
  { to: "/files", label: "Files", icon: FolderTree, end: false },
  { to: "/snapshots", label: "Snapshots", icon: History, end: false },
  { to: "/branches", label: "Branches", icon: GitBranch, end: false },
  { to: "/status", label: "Status", icon: Activity, end: false },
];

export function Sidebar() {
  const { meta, currentName } = useWorkspace();
  return (
    <aside className="flex w-56 shrink-0 flex-col border-r bg-muted/40">
      <div className="flex h-14 items-center gap-2 border-b px-4">
        <div className="flex h-7 w-7 items-center justify-center rounded-md bg-primary text-xs font-bold text-primary-foreground">
          AV
        </div>
        <div className="leading-tight">
          <div className="text-sm font-semibold">AgentVFS</div>
          <div className="text-[10px] text-muted-foreground">Console</div>
        </div>
      </div>
      <nav className="flex flex-1 flex-col gap-1 p-2">
        {links.map(({ to, label, icon: Icon, end }) => (
          <NavLink
            key={to}
            to={currentName ? `${to}?ws=${encodeURIComponent(currentName)}` : to}
            end={end}
            className={({ isActive }) =>
              cn(
                "flex items-center gap-2 rounded-md px-3 py-2 text-sm text-muted-foreground hover:bg-accent hover:text-accent-foreground",
                isActive && "bg-accent text-accent-foreground",
              )
            }
          >
            <Icon className="h-4 w-4" />
            {label}
          </NavLink>
        ))}
      </nav>
      <div className="border-t p-3 text-xs text-muted-foreground">
        {meta?.mock ? (
          <Badge variant="warning">MOCK</Badge>
        ) : (
          <Badge variant="success">LIVE</Badge>
        )}
        <div className="mt-2 truncate" title={meta?.root}>
          root: {meta?.root ?? "…"}
        </div>
      </div>
    </aside>
  );
}
