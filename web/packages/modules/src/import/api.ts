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
export const READY_SOURCES: ImportSource[] = ["webuzo", "cpanel", "cwp", "directadmin", "vestacp", "plesk", "ispconfig", "interworx"];

/** The panels whose servers are scanned over SSH. */
export type ScanPanel = "webuzo" | "cpanel" | "cwp" | "directadmin" | "vestacp" | "plesk" | "ispconfig" | "interworx";

export interface WebuzoServer {
  host: string;
  ssh_port: number;
  ssh_user?: string;
  password?: string;
  auth_method?: "password" | "ssh_key";
  ssh_key?: string;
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

export function scanServer(panel: ScanPanel, server: WebuzoServer): Promise<WebuzoScan> {
  return apiFetch(`/api/v1/admin/migration/${panel}/scan`, { method: "POST", body: JSON.stringify(server) });
}

export function importFromServer(
  panel: ScanPanel,
  server: WebuzoServer & { host_key_sha256: string },
  accounts: WebuzoPick[],
  onConflict: "fail" | "rename" | "skip",
): Promise<Transfer[]> {
  return apiFetch(`/api/v1/admin/migration/${panel}/import`, {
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

export interface PlanChoice {
  id: string;
  name: string;
}

export async function listPlans(): Promise<PlanChoice[]> {
  const res = await apiFetch<{ items: PlanChoice[] }>("/api/v1/admin/plans");
  return (res.items ?? []).map((p) => ({ id: p.id, name: p.name }));
}

/** "Create user with": the backup's plan (by name), a plan here, or the default plan. */
export type PlanMode = "backup" | "existing" | "default";

export const planFields = (mode: PlanMode, planId: string) => ({
  account_plan_by_name: mode === "backup",
  account_plan_id: mode === "existing" && planId ? planId : undefined,
});

export function importWithAccountLogin(panel: "cpanel" | "directadmin", body: {
  /** DirectAdmin: take the newest backup already in the account's backups folder. */
  use_existing_backup?: boolean;
  host: string;
  port?: number;
  username: string;
  password: string;
  insecure_tls: boolean;
  tenant_username?: string;
  account_plan_by_name: boolean;
  account_plan_id?: string;
  on_conflict: "fail" | "rename" | "skip";
}): Promise<Transfer> {
  return apiFetch(`/api/v1/admin/migration/${panel}/user-import`, {
    method: "POST",
    body: JSON.stringify({ ...body, dry_run: false }),
  });
}

export function importBackupFile(panel: "cpanel" | "directadmin", body: {
  backup_file: string;
  tenant_username: string;
  target_domain: string;
  account_plan_by_name: boolean;
  account_plan_id?: string;
  on_conflict: "fail" | "rename" | "skip";
}): Promise<Transfer> {
  return apiFetch("/api/v1/admin/migration/transfers", {
    method: "POST",
    body: JSON.stringify({ ...body, source_type: panel, dry_run: false }),
  });
}
