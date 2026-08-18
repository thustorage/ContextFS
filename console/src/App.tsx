import { BrowserRouter, Navigate, Route, Routes } from "react-router-dom";
import { AppShell } from "@/components/layout/app-shell";
import { WorkspacesPage } from "@/pages/workspaces";
import { FilesPage } from "@/pages/files";
import { SnapshotsPage } from "@/pages/snapshots";
import { BranchesPage } from "@/pages/branches";
import { StatusPage } from "@/pages/status";

export default function App() {
  return (
    <BrowserRouter>
      <Routes>
        <Route element={<AppShell />}>
          <Route index element={<WorkspacesPage />} />
          <Route path="files" element={<FilesPage />} />
          <Route path="snapshots" element={<SnapshotsPage />} />
          <Route path="branches" element={<BranchesPage />} />
          <Route path="status" element={<StatusPage />} />
          <Route path="*" element={<Navigate to="/" replace />} />
        </Route>
      </Routes>
    </BrowserRouter>
  );
}
