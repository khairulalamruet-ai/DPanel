import { apiFetch } from "@builtpanel/api";
import type { JobView } from "../cron/api";

export { listNodeChoices, type NodeChoice } from "../nodes/api";

const enc = encodeURIComponent;

/** A `202` answer: the node is slow and the request should be repeated. */
interface Pending {
  operation_id: string;
}

const isPending = (v: unknown): v is Pending =>
  typeof v === "object" && v !== null && "operation_id" in v && !("uname" in v) && !("cpu_percent" in v);

/** Asks again (up to about 20 seconds) while the node answers "not yet". */
async function fromNode<T>(path: string): Promise<T> {
  for (let i = 0; i < 10; i++) {
    const res = await apiFetch<T | Pending>(path);
    if (!isPending(res)) return res as T;
    await new Promise((r) => setTimeout(r, 2000));
  }
  throw new Error("The node did not answer in time; try again.");
}

// ------------------------------------------------------------------ hardware and readings

export interface Processor {
  index: number;
  vendor: string;
  model: string;
  mhz: number;
  cache_kib: number;
}

export interface MemoryUse {
  total: number;
  used: number;
  free: number;
  shared: number;
  buff_cache: number;
  available: number;
  swap_total: number;
  swap_used: number;
}

export interface FileSystemUse {
  source: string;
  fstype: string;
  mount: string;
  size: number;
  used: number;
  available: number;
  inodes_total: number;
  inodes_used: number;
}

export interface BlockDevice {
  name: string;
  kind: string;
  parent?: string | null;
  size: number;
  model: string;
}

export interface ServerHardware {
  uname: string;
  processors: Processor[];
  max_mhz: number;
  memory: MemoryUse;
  filesystems: FileSystemUse[];
  disks: BlockDevice[];
}

export interface ServerStats {
  cpu_percent: number;
  cpu_cores_percent: number[];
  load: number[];
  memory_total_bytes: number;
  memory_used_bytes: number;
  swap_total_bytes: number;
  swap_used_bytes: number;
}

export function loadHardware(nodeId: string): Promise<ServerHardware> {
  return fromNode<ServerHardware>(`/api/v1/admin/nodes/${enc(nodeId)}/server/hardware`);
}

export function loadStats(nodeId: string): Promise<ServerStats> {
  return fromNode<ServerStats>(`/api/v1/admin/nodes/${enc(nodeId)}/server/stats`);
}

// ------------------------------------------------------------------ bandwidth

export interface BandwidthDay {
  day: number;
  received_bytes: number;
  sent_bytes: number;
}

export interface Bandwidth {
  month: string;
  days: BandwidthDay[];
  received_bytes: number;
  sent_bytes: number;
  total_gb?: number | null;
  alert_gb?: number | null;
}

export function loadBandwidth(nodeId: string, month?: string): Promise<Bandwidth> {
  return apiFetch<Bandwidth>(`/api/v1/admin/usage/nodes/${enc(nodeId)}/bandwidth`, {
    params: { month },
  });
}

export async function setBandwidthLimits(
  nodeId: string,
  totalGb: number | null,
  alertGb: number | null,
): Promise<void> {
  await apiFetch(`/api/v1/admin/usage/nodes/${enc(nodeId)}/bandwidth`, {
    method: "PUT",
    body: JSON.stringify({ total_gb: totalGb, alert_gb: alertGb }),
  });
}

// ------------------------------------------------------------------ cron jobs of an account

export interface HostingChoice {
  tenantId: string;
  username: string;
  nodeName: string;
}

/** Every hosting account (up to 500), for the account picker. */
export async function listHostingChoices(): Promise<HostingChoice[]> {
  const res = await apiFetch<{
    items: { username: string; tenant?: { id: string; username: string; node_name: string } | null }[];
  }>("/api/v1/admin/users", { params: { limit: 500, offset: 0 } });
  return res.items
    .filter((u) => u.tenant)
    .map((u) => ({ tenantId: u.tenant!.id, username: u.tenant!.username, nodeName: u.tenant!.node_name }))
    .sort((a, b) => a.username.localeCompare(b.username));
}

export interface CronJobInput {
  name: string;
  schedule: string;
  command: string;
  timeout_seconds: number;
  enabled: boolean;
}

const cronBase = (tenantId: string) => `/api/v1/admin/tenants/${enc(tenantId)}/cron-jobs`;

export async function listAccountCron(tenantId: string): Promise<{ items: JobView[]; limit?: number | null }> {
  return apiFetch(cronBase(tenantId));
}

export async function createAccountCron(tenantId: string, job: CronJobInput): Promise<JobView> {
  return apiFetch(cronBase(tenantId), { method: "POST", body: JSON.stringify(job) });
}

export async function changeAccountCron(tenantId: string, id: string, job: CronJobInput): Promise<JobView> {
  return apiFetch(`${cronBase(tenantId)}/${enc(id)}`, { method: "PUT", body: JSON.stringify(job) });
}

export async function deleteAccountCron(tenantId: string, id: string): Promise<void> {
  await apiFetch(`${cronBase(tenantId)}/${enc(id)}`, { method: "DELETE" });
}

export async function runAccountCron(tenantId: string, id: string): Promise<void> {
  await apiFetch(`${cronBase(tenantId)}/${enc(id)}/run`, { method: "POST" });
}

// ------------------------------------------------------------------ notices and news

export interface Notice {
  key: string;
  kind: string;
  severity: "info" | "warning" | "critical";
  node_id?: string | null;
  node_name?: string | null;
  value?: number | null;
  detail?: string | null;
  text: string;
}

export function loadNotices(): Promise<{ items: Notice[]; dismissed: number }> {
  return apiFetch("/api/v1/admin/notices");
}

export async function dismissNotice(key: string, days: number): Promise<void> {
  await apiFetch("/api/v1/admin/notices/dismiss", { method: "POST", body: JSON.stringify({ key, days }) });
}

export interface NewsItem {
  version: string;
  title: string;
  published_at: string;
  notes: string;
  url: string;
  installed: boolean;
}

export function loadNews(refresh = false): Promise<{ items: NewsItem[]; current_version: string }> {
  return apiFetch("/api/v1/admin/news", { params: { refresh: refresh ? "true" : undefined } });
}

// ------------------------------------------------------------------ mail preferences

export interface MailPreference {
  event_type: string;
  for_clients: boolean;
  for_admins: boolean;
  to_clients: boolean;
  to_admins: boolean;
}

export function loadMailPreferences(): Promise<{ items: MailPreference[] }> {
  return apiFetch("/api/v1/admin/notifications/mail-preferences");
}

export async function saveMailPreferences(items: MailPreference[]): Promise<void> {
  await apiFetch("/api/v1/admin/notifications/mail-preferences", {
    method: "PUT",
    body: JSON.stringify({ items }),
  });
}

// ------------------------------------------------------------------ terminal

export async function terminalHostKey(nodeId: string): Promise<{ host: string; port: number; host_key_sha256: string }> {
  return apiFetch(`/api/v1/admin/nodes/${enc(nodeId)}/terminal/host-key`, { method: "POST" });
}

/** The terminal's WebSocket address on this panel. */
export function terminalUrl(nodeId: string): string {
  const proto = window.location.protocol === "https:" ? "wss:" : "ws:";
  return `${proto}//${window.location.host}/api/v1/admin/nodes/${enc(nodeId)}/terminal`;
}

// ------------------------------------------------------------------ formatting

export function bytes(n: number, digits = 1): string {
  if (!Number.isFinite(n) || n <= 0) return "0 B";
  const units = ["B", "KB", "MB", "GB", "TB", "PB"];
  const i = Math.min(units.length - 1, Math.floor(Math.log(n) / Math.log(1024)));
  return `${(n / 1024 ** i).toFixed(i === 0 ? 0 : digits)} ${units[i]}`;
}

export const percent = (part: number, whole: number): number =>
  whole > 0 ? Math.min(100, Math.max(0, Math.round((part / whole) * 100))) : 0;
