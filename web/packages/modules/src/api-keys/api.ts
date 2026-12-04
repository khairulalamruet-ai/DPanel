import { apiFetch } from "@builtpanel/api";
import type { components } from "@builtpanel/api";

export type ApiKey = components["schemas"]["ApiKey"];
export type ApiTool = components["schemas"]["ToolView"];
export type ApiTools = components["schemas"]["ApiTools"];
export type NewApiKey = components["schemas"]["NewApiKey"];
export type ApiKeyChange = components["schemas"]["ApiKeyChange"];
export type CreatedApiKey = components["schemas"]["CreatedApiKey"];
export type KeyKind = "api" | "mcp";

const BASE = "/api/v1/account/api-keys";

export const listKeys = (kind: KeyKind) =>
  apiFetch<{ keys: ApiKey[] }>(BASE, { params: { kind } }).then((r) => r.keys ?? []);

export const listTools = () => apiFetch<ApiTools>("/api/v1/account/api-tools");

export const createKey = (body: NewApiKey) =>
  apiFetch<CreatedApiKey>(BASE, { method: "POST", body: JSON.stringify(body) });

export const changeKey = (id: string, body: ApiKeyChange) =>
  apiFetch<ApiKey>(`${BASE}/${encodeURIComponent(id)}`, { method: "PUT", body: JSON.stringify(body) });

export const deleteKeys = (ids: string[]) =>
  apiFetch<{ deleted: number }>(`${BASE}/delete`, { method: "POST", body: JSON.stringify({ ids }) });

export const setMcpEnabled = (mcp_enabled: boolean) =>
  apiFetch("/api/v1/admin/api-keys/settings", { method: "PUT", body: JSON.stringify({ mcp_enabled }) });

export const confirmPassword = (password: string) =>
  apiFetch("/api/v1/auth/sudo", { method: "POST", body: JSON.stringify({ password }) });

/** Whether an error asks for the password again (sudo mode ran out). */
export function needsPassword(err: any): boolean {
  return err?.status === 403 && (err?.code === "reauth_required" || err?.details?.code === "reauth_required");
}

export function errorText(err: any, fallback: string): string {
  return err?.details?.detail || err?.message || fallback;
}

/** The address an MCP client connects to. */
export function mcpEndpoint(path: string): string {
  const origin = typeof window !== "undefined" ? window.location.origin : "";
  return `${origin}${path}`;
}

/** Client settings for a key: the key is left as a placeholder when it is not known any more. */
export function clientConfig(client: "claude" | "cursor" | "cli", url: string, key?: string): string {
  const secret = key ?? "<your MCP key>";
  if (client === "cli") {
    return `claude mcp add --transport http builtpanel ${url} --header "Authorization: Bearer ${secret}"`;
  }
  const server =
    client === "claude"
      ? { type: "http", url, headers: { Authorization: `Bearer ${secret}` } }
      : { url, headers: { Authorization: `Bearer ${secret}` } };
  return JSON.stringify({ mcpServers: { builtpanel: server } }, null, 2);
}

/** IP rules from a text box: one per line or comma-separated. */
export function parseIps(text: string): string[] {
  return text
    .split(/[\s,]+/)
    .map((s) => s.trim())
    .filter(Boolean);
}
