import React from "react";
import { describe, it, expect, vi, beforeEach } from "vitest";
import { render, screen, fireEvent, waitFor, within } from "@testing-library/react";
import { AdminSslPage } from "./AdminSslPage";

const mockApiFetch = vi.fn();
vi.mock("@builtpanel/api", () => ({
  apiFetch: (...args: any[]) => mockApiFetch(...args),
  untilAnswered: (ask: () => Promise<unknown>) => ask(),
}));
vi.mock("@builtpanel/i18n", () => ({
  useTranslation: () => ({
    t: (key: string, params?: Record<string, any>) =>
      params ? `${key} ${Object.entries(params).map(([k, v]) => `${k}=${v}`).join(" ")}` : key,
  }),
}));
const mockToast = vi.fn();
vi.mock("@builtpanel/ui", async () => {
  const actual = await vi.importActual<any>("@builtpanel/ui");
  return { ...actual, useToast: () => ({ toast: mockToast }) };
});

const NODE = "11111111-1111-1111-1111-111111111111";
const D1 = "22222222-2222-2222-2222-222222222222";
const D2 = "33333333-3333-3333-3333-333333333333";

const entry = (id: string, domain: string, state: string, kind = "acme") => ({
  domain_id: id,
  domain,
  domain_kind: "primary",
  domain_status: "active",
  node_id: NODE,
  username: "alice",
  auto_ssl: true,
  ssl: { state, kind, issuer: state === "none" ? null : "R11", key_type: "p256", not_after: null, days_left: null },
});

const CERTS = { items: [entry(D1, "a.com", "valid"), entry(D2, "b.com", "none")], total: 2 };
const SERVICES = {
  node_id: NODE,
  mail_hostname: "mail.host.com",
  items: [
    { service: "panel", source: null, host: null, state: "default", error: null, certificate: null, reported_at: null },
    { service: "mail", source: "self_signed", host: "mail.host.com", state: "applied", error: null, certificate: null, reported_at: 1 },
    { service: "ftp", source: null, host: null, state: "default", error: null, certificate: null, reported_at: null },
  ],
};

type Handler = (path: string, init?: any) => unknown;
function routes(extra: Handler = () => undefined) {
  mockApiFetch.mockImplementation(async (path: string, init?: any) => {
    const special = extra(path, init);
    if (special !== undefined) {
      if (special instanceof Error) throw special;
      return special;
    }
    if (path === "/api/v1/admin/nodes") return { items: [{ id: NODE, name: "node1", status: "online" }] };
    if (path === "/api/v1/admin/ssl/certificates") return CERTS;
    if (path === "/api/v1/admin/ssl/services") return SERVICES;
    if (path === "/api/v1/admin/ssl/logs") return { node_id: NODE, available: true, partial: false, entries: [] };
    if (path === "/api/v1/admin/settings/domains") return { values: { ssl_key_type: "p384" } };
    throw new Error(`unexpected ${path}`);
  });
}

const call = (path: string, method?: string) =>
  mockApiFetch.mock.calls.find(([p, init]) => p === path && (!method || init?.method === method));

describe("AdminSslPage", () => {
  beforeEach(() => {
    mockApiFetch.mockReset();
    mockToast.mockReset();
  });

  it("lists every domain's certificate and renews the ones chosen", async () => {
    routes((path) =>
      path === "/api/v1/admin/ssl/renew"
        ? { queued: [{ node_id: NODE, operation_id: "op", domains: 1 }], skipped: [] }
        : undefined,
    );
    render(<AdminSslPage />);
    const rows = await screen.findAllByTestId("ssl-row");
    expect(rows).toHaveLength(2);
    expect(within(rows[0]).getByText("a.com")).toBeTruthy();
    expect(within(rows[0]).getByTestId("ssl-state-valid")).toBeTruthy();
    expect(within(rows[1]).getByTestId("ssl-state-none")).toBeTruthy();

    fireEvent.click(screen.getByLabelText("a.com"));
    fireEvent.click(screen.getByTestId("ssl-renew-selected"));
    await waitFor(() => expect(call("/api/v1/admin/ssl/renew", "POST")).toBeTruthy());
    expect(JSON.parse(call("/api/v1/admin/ssl/renew", "POST")![1].body)).toEqual({ domain_ids: [D1] });
    await waitFor(() =>
      expect(mockToast).toHaveBeenCalledWith(
        expect.objectContaining({ description: "sslAdmin.certificates.queued count=1" }),
      ),
    );
  });

  it("filters by state through the server", async () => {
    routes();
    render(<AdminSslPage />);
    await screen.findAllByTestId("ssl-row");
    fireEvent.change(screen.getByTestId("ssl-state-filter"), { target: { value: "expired" } });
    await waitFor(() =>
      expect(
        mockApiFetch.mock.calls.some(
          ([p, init]) => p === "/api/v1/admin/ssl/certificates" && init?.params?.state === "expired",
        ),
      ).toBe(true),
    );
  });

  it("asks for the password when turning automatic SSL off needs it, then does it", async () => {
    let confirmed = false;
    routes((path) => {
      if (path === "/api/v1/auth/sudo") {
        confirmed = true;
        return {};
      }
      if (path === "/api/v1/admin/ssl/auto") {
        if (!confirmed) return Object.assign(new Error("reauth"), { status: 403, code: "reauth_required" });
        return { changed: 1 };
      }
      return undefined;
    });
    render(<AdminSslPage />);
    await screen.findAllByTestId("ssl-row");
    fireEvent.click(screen.getByLabelText("b.com"));
    fireEvent.click(screen.getByTestId("ssl-auto-off"));
    const password = await screen.findByTestId("input-sudo-modal-password");
    fireEvent.change(password, { target: { value: "secret" } });
    fireEvent.submit(password.closest("form")!);
    await waitFor(() =>
      expect(mockToast).toHaveBeenCalledWith(expect.objectContaining({ title: "sslAdmin.certificates.autoChanged count=1" })),
    );
    const sent = mockApiFetch.mock.calls.filter(([p]) => p === "/api/v1/admin/ssl/auto");
    expect(JSON.parse(sent[sent.length - 1][1].body)).toEqual({ domain_ids: [D2], enabled: false });
  });

  it("revokes a certificate with the reason chosen, after the password, and says a new one is coming", async () => {
    let confirmed = false;
    routes((path) => {
      if (path === "/api/v1/auth/sudo") {
        confirmed = true;
        return {};
      }
      if (path === "/api/v1/admin/ssl/revoke") {
        if (!confirmed) return Object.assign(new Error("reauth"), { status: 403, code: "reauth_required" });
        return { domain: "a.com", issuer: "acme-v02.api.letsencrypt.org-directory", renewing: true };
      }
      return undefined;
    });
    render(<AdminSslPage />);
    const rows = await screen.findAllByTestId("ssl-row");
    // No certificate yet: nothing to revoke.
    expect((within(rows[1]).getByTestId("ssl-revoke") as HTMLButtonElement).disabled).toBe(true);
    fireEvent.click(within(rows[0]).getByTestId("ssl-revoke"));
    await screen.findByTestId("ssl-revoke-dialog");
    fireEvent.change(screen.getByTestId("ssl-revoke-reason"), { target: { value: "superseded" } });
    fireEvent.click(screen.getByTestId("ssl-revoke-confirm"));
    const password = await screen.findByTestId("input-sudo-modal-password");
    fireEvent.change(password, { target: { value: "secret" } });
    fireEvent.submit(password.closest("form")!);
    await waitFor(() =>
      expect(mockToast).toHaveBeenCalledWith(
        expect.objectContaining({ description: "sslAdmin.revoke.renewing domain=a.com" }),
      ),
    );
    const sent = mockApiFetch.mock.calls.filter(([p]) => p === "/api/v1/admin/ssl/revoke");
    expect(JSON.parse(sent[sent.length - 1][1].body)).toEqual({ domain_id: D1, reason: "superseded" });
  });

  it("shows each service's certificate and uploads one for the mail server", async () => {
    routes((path, init) =>
      path === "/api/v1/admin/ssl/services/mail" && init?.method === "PUT"
        ? { service: "mail", source: "custom", host: "mail.host.com", version: 2 }
        : undefined,
    );
    render(<AdminSslPage />);
    fireEvent.click(screen.getByTestId("ssl-tab-services"));
    const mail = await screen.findByTestId("ssl-service-mail");
    expect(within(mail).getByTestId("ssl-state-applied")).toBeTruthy();
    expect(screen.getByTestId("ssl-service-panel")).toBeTruthy();
    expect(screen.getByTestId("ssl-service-ftp")).toBeTruthy();

    fireEvent.click(screen.getByTestId("ssl-choose-mail"));
    fireEvent.click(await screen.findByTestId("ssl-source-custom"));
    fireEvent.change(screen.getByTestId("ssl-service-certificate"), { target: { value: "-----BEGIN CERTIFICATE-----" } });
    fireEvent.change(screen.getByTestId("ssl-service-key"), { target: { value: "-----BEGIN PRIVATE KEY-----" } });
    fireEvent.click(screen.getByTestId("ssl-service-save"));
    await waitFor(() => expect(call("/api/v1/admin/ssl/services/mail", "PUT")).toBeTruthy());
    const body = JSON.parse(call("/api/v1/admin/ssl/services/mail", "PUT")![1].body);
    expect(body).toMatchObject({
      node_id: NODE,
      source: "custom",
      certificate: "-----BEGIN CERTIFICATE-----",
      private_key: "-----BEGIN PRIVATE KEY-----",
    });
  });

  it("reads the SSL log of a domain", async () => {
    routes((path, init) =>
      path === "/api/v1/admin/ssl/logs" && init?.params?.domain === "a.com"
        ? {
            node_id: NODE,
            available: true,
            partial: false,
            entries: [
              { at_ms: 1_700_000_000_000, level: "error", logger: "tls.obtain", domain: "a.com", message: "could not get a certificate", error: "rate limited" },
            ],
          }
        : undefined,
    );
    render(<AdminSslPage />);
    fireEvent.click(screen.getByTestId("ssl-tab-log"));
    fireEvent.change(await screen.findByTestId("ssl-log-domain"), { target: { value: "a.com" } });
    fireEvent.click(screen.getByTestId("ssl-log-read"));
    const row = await screen.findByTestId("ssl-log-row");
    expect(within(row).getByText(/could not get a certificate/)).toBeTruthy();
  });

  it("saves the key type of new certificates", async () => {
    routes((path, init) => (path === "/api/v1/admin/settings/domains" && init?.method === "PUT" ? {} : undefined));
    render(<AdminSslPage />);
    fireEvent.click(screen.getByTestId("ssl-tab-settings"));
    const p384 = (await screen.findByTestId("ssl-key-p384")) as HTMLInputElement;
    await waitFor(() => expect(p384.checked).toBe(true));
    fireEvent.click(screen.getByTestId("ssl-key-rsa4096"));
    fireEvent.click(screen.getByTestId("ssl-key-save"));
    await waitFor(() => expect(call("/api/v1/admin/settings/domains", "PUT")).toBeTruthy());
    expect(JSON.parse(call("/api/v1/admin/settings/domains", "PUT")![1].body)).toEqual({
      values: { ssl_key_type: "rsa4096" },
    });
  });
});
