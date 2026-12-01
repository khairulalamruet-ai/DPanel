import { apiFetch } from "@builtpanel/api";

/** The panels the Import menu lists, in its order. */
export const IMPORT_SOURCES = [
  "webuzo",
  "cpanel",
  "cwp",
  "directadmin",
  "vestacp",
  "plesk",
  "interworx",
  "ispconfig",
] as const;
export type ImportSource = (typeof IMPORT_SOURCES)[number];

/** The ones that can be imported from today. */
export const READY_SOURCES: ImportSource[] = ["webuzo"];

export interface WebuzoServer {
  host: string;
  ssh_port: number;
  password: string;
  host_key_sha256?: string;
}

export interface WebuzoAccount {
  username: string;
  domain?: string | null;
  email?: string | null;
  plan?: string | null;
  owner?: string | null;
  domains: number;
  created?: number | null;
  exists_here: boolean;
}

export interface WebuzoScan {
  host_key: string;
  confirmed: boolean;
  accounts: WebuzoAccount[];
}

export interface WebuzoPick {
  username: string;
  tenant_username?: string;
  target_domain: string;
}

export interface TransferStep {
  id: string;
  name: string;
  status: string;
  details?: string | null;
}

export interface Transfer {
  id: string;
  source_type: string;
  source_host?: string | null;
  tenant_username: string;
  target_domain: string;
  dry_run: boolean;
  status: "pending" | "running" | "completed" | "failed" | "cancelled";
  progress_percent: number;
  current_step: string;
  steps: TransferStep[];
  logs: string[];
  error_message?: string | null;
  created_at: string;
  updated_at: string;
}

export function scanWebuzo(server: WebuzoServer): Promise<WebuzoScan> {
  return apiFetch("/api/v1/admin/migration/webuzo/scan", { method: "POST", body: JSON.stringify(server) });
}

export function importFromWebuzo(
  server: WebuzoServer & { host_key_sha256: string },
  accounts: WebuzoPick[],
  onConflict: "fail" | "rename" | "skip",
): Promise<Transfer[]> {
  return apiFetch("/api/v1/admin/migration/webuzo/import", {
    method: "POST",
    body: JSON.stringify({ ...server, accounts, on_conflict: onConflict, dry_run: false }),
  });
}

export async function listTransfers(source: string): Promise<Transfer[]> {
  const all = await apiFetch<Transfer[]>("/api/v1/admin/migration/transfers");
  return all.filter((t) => t.source_type === source);
}

export async function deleteTransfer(id: string): Promise<void> {
  await apiFetch(`/api/v1/admin/migration/transfers/${encodeURIComponent(id)}`, { method: "DELETE" });
}

export async function cancelTransfer(id: string): Promise<void> {
  await apiFetch(`/api/v1/admin/migration/transfers/${encodeURIComponent(id)}/cancel`, { method: "POST" });
}
