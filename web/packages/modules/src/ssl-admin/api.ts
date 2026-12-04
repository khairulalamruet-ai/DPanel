import { apiFetch, untilAnswered } from "@builtpanel/api";
import type { components } from "@builtpanel/api";

export { listNodeChoices, type NodeChoice } from "../nodes/api";

type Schemas = components["schemas"];
export type CertificateEntry = Schemas["CertificateEntry"];
export type CertificateList = Schemas["CertificateList"];
export type RenewQueued = Schemas["RenewQueued"];
export type SslLog = Schemas["SslLog"];
export type SslLogEntry = Schemas["SslLogEntry"];
export type ServiceCertificateList = Schemas["ServiceCertificateList"];
export type ServiceCertificateView = Schemas["ServiceCertificateView"];
export type ServiceCertificateChosen = Schemas["ServiceCertificateChosen"];
export type RevokeReason = Schemas["RevokeReason"];
export type Revoked = Schemas["Revoked"];
export type RevokePending = Schemas["RevokePending"];

const enc = encodeURIComponent;

/** The filters of the certificate list. */
export interface CertificateFilter {
  q?: string;
  /** `none`, `valid`, `expiring` or `expired`. */
  state?: string;
  /** `acme` or `custom`. */
  kind?: string;
  limit?: number;
  offset?: number;
}

export function listCertificates(f: CertificateFilter): Promise<CertificateList> {
  return apiFetch<CertificateList>("/api/v1/admin/ssl/certificates", {
    params: {
      q: f.q?.trim() || undefined,
      state: f.state || undefined,
      kind: f.kind || undefined,
      limit: f.limit ?? 50,
      offset: f.offset ?? 0,
    },
  });
}

/** Gets new certificates for these domains at once. */
export function renewCertificates(domainIds: string[]): Promise<RenewQueued> {
  return apiFetch<RenewQueued>("/api/v1/admin/ssl/renew", {
    method: "POST",
    body: JSON.stringify({ domain_ids: domainIds }),
  });
}

/** Gets a certificate for every active domain that has none (or one that has ended). */
export function installMissing(): Promise<RenewQueued> {
  return apiFetch<RenewQueued>("/api/v1/admin/ssl/install-missing", { method: "POST" });
}

/** Why a certificate is revoked, as the CA is told. */
export const REVOKE_REASONS: RevokeReason[] = [
  "key_compromise",
  "superseded",
  "cessation_of_operation",
  "affiliation_changed",
  "unspecified",
];

/**
 * Revokes one domain's automatic certificate and gets it a new one (needs a recent sign-in).
 * A node that is slow to answer gives the operation instead.
 */
export function revokeCertificate(domainId: string, reason: RevokeReason): Promise<Revoked | RevokePending> {
  return apiFetch<Revoked | RevokePending>("/api/v1/admin/ssl/revoke", {
    method: "POST",
    body: JSON.stringify({ domain_id: domainId, reason }),
  });
}

/** Turns automatic SSL on or off for these domains (needs a recent sign-in). */
export function setAutoSsl(domainIds: string[], enabled: boolean): Promise<{ changed: number }> {
  return apiFetch<{ changed: number }>("/api/v1/admin/ssl/auto", {
    method: "PUT",
    body: JSON.stringify({ domain_ids: domainIds, enabled }),
  });
}

/** What a node's web server logged about certificates; asks again while the node is slow. */
export function readSslLog(q: { domain?: string; nodeId?: string; sinceMs?: number; limit?: number }): Promise<SslLog> {
  return untilAnswered(
    () =>
      apiFetch<SslLog>("/api/v1/admin/ssl/logs", {
        params: {
          domain: q.domain?.trim() || undefined,
          node_id: q.domain?.trim() ? undefined : q.nodeId,
          since_ms: q.sinceMs,
          limit: q.limit ?? 200,
        },
      }),
    { intervalMs: 2000, tries: 10 },
  );
}

export function listServiceCertificates(nodeId: string): Promise<ServiceCertificateList> {
  return apiFetch<ServiceCertificateList>("/api/v1/admin/ssl/services", { params: { node_id: nodeId } });
}

/** A choice for one service: `automatic`, `custom`, `domain` or `self_signed`. */
export interface ServiceChoice {
  source: "automatic" | "custom" | "domain" | "self_signed";
  host?: string;
  certificate?: string;
  privateKey?: string;
  domainId?: string;
}

export function chooseServiceCertificate(
  nodeId: string,
  service: string,
  choice: ServiceChoice,
): Promise<ServiceCertificateChosen> {
  const body: Record<string, unknown> = { node_id: nodeId, source: choice.source };
  if (choice.host?.trim()) body.host = choice.host.trim();
  if (choice.source === "custom") {
    body.certificate = choice.certificate?.trim();
    body.private_key = choice.privateKey?.trim();
  }
  if (choice.source === "domain") body.domain_id = choice.domainId;
  return apiFetch<ServiceCertificateChosen>(`/api/v1/admin/ssl/services/${enc(service)}`, {
    method: "PUT",
    body: JSON.stringify(body),
  });
}

/** Back to the default: the web server's own for the panel, a self-signed one otherwise. */
export function resetServiceCertificate(nodeId: string, service: string): Promise<ServiceCertificateChosen> {
  return apiFetch<ServiceCertificateChosen>(
    `/api/v1/admin/ssl/services/${enc(service)}?node_id=${enc(nodeId)}`,
    { method: "DELETE" },
  );
}

/** The kinds of key new certificates may get. */
export const KEY_TYPES = ["p256", "p384", "rsa2048", "rsa4096"] as const;

export async function readKeyType(): Promise<string> {
  const view = await apiFetch<{ values: Record<string, unknown> }>("/api/v1/admin/settings/domains");
  const v = view.values?.ssl_key_type;
  return typeof v === "string" ? v : "p256";
}

export async function saveKeyType(keyType: string): Promise<void> {
  await apiFetch("/api/v1/admin/settings/domains", {
    method: "PUT",
    body: JSON.stringify({ values: { ssl_key_type: keyType } }),
  });
}

/** Whether an error asks the administrator to confirm their password first. */
export function needsReauth(err: unknown): boolean {
  const e = err as { status?: number; code?: string; details?: { code?: string } };
  return e?.status === 403 && (e.code === "reauth_required" || e.details?.code === "reauth_required");
}

/** Confirms the administrator's password (sudo mode) for the changes that need it. */
export async function confirmPassword(password: string): Promise<void> {
  await apiFetch("/api/v1/auth/sudo", { method: "POST", body: JSON.stringify({ password }) });
}
