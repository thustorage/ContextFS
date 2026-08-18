import { Outlet } from "react-router-dom";
import { Sidebar } from "@/components/layout/sidebar";
import { HeaderToolbar } from "@/components/layout/header-toolbar";
import { Toaster } from "@/components/ui/toaster";
import { WorkspaceProvider } from "@/hooks/use-workspace";

export function AppShell() {
  return (
    <WorkspaceProvider>
      <div className="flex h-screen w-screen overflow-hidden">
        <Sidebar />
        <div className="flex min-w-0 flex-1 flex-col">
          <HeaderToolbar />
          <main className="min-h-0 flex-1 overflow-auto p-4">
            <Outlet />
          </main>
        </div>
      </div>
      <Toaster />
    </WorkspaceProvider>
  );
}
