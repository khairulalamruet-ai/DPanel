import { apiFetch, untilAnswered } from "@builtpanel/api";
import type { components } from "@builtpanel/api";

export { listNodeChoices, type NodeChoice } from "../nodes/api";
export { confirmPassword, needsReauth } from "../ssl-admin/api";

type Schemas = components["schemas"];
export type IpView = Schemas["IpView"];
export type IpList = Schemas["IpList"];
export type AddedIps = Schemas["AddedIps"];
export type DomainIpView = Schemas["DomainIpView"];
export type DomainIpList = Schemas["DomainIpList"];
export type AssignedIps = Schemas["AssignedIps"];
export type IpMigration = Schemas["IpMigration"];
export type PlannedMove = Schemas["PlannedMove"];
export type ResolversView = Schemas["ResolversView"];
export type HostnameCheck = Schemas["HostnameCheck"];
export type HostnameChanged = Schemas["HostnameChanged"];
export type NodePending = Schemas["NodePending"];

const enc = encodeURIComponent;

/** Whether the node has not answered yet (the change goes on there). */
export function isPending(x: unknown): x is NodePending {
  return x !== null && typeof x === "object" && "operation_id" in (x as object);
}

// ------------------------------------------------------------------------- the IP list

export function listIps(f: { nodeId?: string; q?: string }): Promise<IpList> {
  return apiFetch<IpList>("/api/v1/admin/ips", {
    params: { node_id: f.nodeId || undefined, q: f.q?.trim() || undefined },
  });
}

/** Reads the node's interfaces again; asks again while the node is slow. */
export function rescanIps(nodeId: string): Promise<IpList> {
  return untilAnswered(
    () => apiFetch<IpList>(`/api/v1/admin/nodes/${enc(nodeId)}/ips/rescan`, { method: "POST" }),
    { intervalMs: 2000, tries: 5 },
  );
}

export interface IpChanges {
  prefix?: number;
  kind?: "shared" | "dedicated";
  locked?: boolean;
  enabled?: boolean;
  note?: string;
  main?: boolean;
  configured?: boolean;
}

export function updateIp(id: string, changes: IpChanges): Promise<IpView> {
  return apiFetch<IpView>(`/api/v1/admin/ips/${enc(id)}`, {
    method: "PATCH",
    body: JSON.stringify(changes),
  });
}

/** Removes addresses (needs a recent sign-in). */
export function deleteIps(ids: string[]): Promise<unknown> {
  return apiFetch("/api/v1/admin/ips", { method: "DELETE", body: JSON.stringify({ ids }) });
}

export interface NewIps {
  /** One entry a line: an address, a range `a-b` or a network `a/n`. */
  addresses: string[];
  generate?: { network: string; count: number } | null;
  kind?: "shared" | "dedicated";
  note?: string;
  interface?: string;
  configure?: boolean;
}

/** Adds addresses to a server's list (needs a recent sign-in). */
export function addIps(nodeId: string, n: NewIps): Promise<AddedIps> {
  return apiFetch<AddedIps>(`/api/v1/admin/nodes/${enc(nodeId)}/ips`, {
    method: "POST",
    body: JSON.stringify({
      addresses: n.addresses.map((a) => a.trim()).filter(Boolean),
      generate_ipv6: n.generate ?? undefined,
      kind: n.kind,
      note: n.note?.trim() || undefined,
      interface: n.interface?.trim() || undefined,
      configure: n.configure ?? false,
    }),
  });
}

// ----------------------------------------------------------------------- domain addresses

export function listDomainIps(f: {
  nodeId?: string;
  q?: string;
  ipId?: string;
  limit?: number;
  offset?: number;
}): Promise<DomainIpList> {
  return apiFetch<DomainIpList>("/api/v1/admin/domain-ips", {
    params: {
      node_id: f.nodeId || undefined,
      q: f.q?.trim() || undefined,
      ip_id: f.ipId || undefined,
      limit: f.limit ?? 50,
      offset: f.offset ?? 0,
    },
  });
}

/** `main`, an address id, or undefined (unchanged). */
export function assignIps(domainIds: string[], ipv4?: string, ipv6?: string): Promise<AssignedIps> {
  return apiFetch<AssignedIps>("/api/v1/admin/domain-ips", {
    method: "PUT",
    body: JSON.stringify({ domain_ids: domainIds, ipv4: ipv4 || undefined, ipv6: ipv6 || undefined }),
  });
}

// ---------------------------------------------------------------------------- migration

export interface MovePair {
  from: string;
  to: string;
}

/** Reads `old new` (or `old -> new`) pairs, one a line. */
export function parsePairs(text: string): MovePair[] {
  return text
    .split("\n")
    .map((l) => l.trim())
    .filter(Boolean)
    .map((l) => {
      const [from = "", to = ""] = l.split(/\s*(?:->|=>|,|\s)\s*/).filter(Boolean);
      return { from, to };
    });
}

export function previewMigration(nodeId: string, pairs: MovePair[]): Promise<IpMigration> {
  return apiFetch<IpMigration>("/api/v1/admin/ips/migrate/preview", {
    method: "POST",
    body: JSON.stringify({ node_id: nodeId, pairs }),
  });
}

/** Moves the server to the new addresses (needs a recent sign-in). */
export function migrateIps(nodeId: string, pairs: MovePair[]): Promise<IpMigration> {
  return apiFetch<IpMigration>("/api/v1/admin/ips/migrate", {
    method: "POST",
    body: JSON.stringify({ node_id: nodeId, pairs }),
  });
}

// ------------------------------------------------------------------ host name and resolvers

/** The resolvers, read on the server; asks again while the node is slow. */
export function getResolvers(nodeId: string): Promise<ResolversView> {
  return untilAnswered(() => apiFetch<ResolversView>(`/api/v1/admin/nodes/${enc(nodeId)}/resolvers`), {
    intervalMs: 2000,
    tries: 5,
  });
}

/** Each one is asked a question on the server first (needs a recent sign-in). */
export function setResolvers(nodeId: string, servers: string[]): Promise<ResolversView | NodePending> {
  return apiFetch<ResolversView | NodePending>(`/api/v1/admin/nodes/${enc(nodeId)}/resolvers`, {
    method: "PUT",
    body: JSON.stringify({ servers: servers.map((s) => s.trim()).filter(Boolean) }),
  });
}

export function checkHostname(nodeId: string, name: string): Promise<HostnameCheck> {
  return apiFetch<HostnameCheck>(`/api/v1/admin/nodes/${enc(nodeId)}/hostname/check`, {
    method: "POST",
    body: JSON.stringify({ name: name.trim() }),
  });
}

/** Gives the server a new name (needs a recent sign-in). */
export function setHostname(nodeId: string, name: string): Promise<HostnameChanged | NodePending> {
  return apiFetch<HostnameChanged | NodePending>(`/api/v1/admin/nodes/${enc(nodeId)}/hostname`, {
    method: "PUT",
    body: JSON.stringify({ name: name.trim() }),
  });
}
