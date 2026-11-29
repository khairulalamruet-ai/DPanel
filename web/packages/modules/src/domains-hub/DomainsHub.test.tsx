import React from "react";
import { describe, it, expect, vi, beforeEach } from "vitest";
import { render, screen, fireEvent, waitFor } from "@testing-library/react";
import { ToastProvider } from "@builtpanel/ui";
import { RateLimitsPage } from "./RateLimitsPage";
import { linesToText, textToLines } from "./ZoneTemplatesPage";
import { DomainsHub } from "./DomainsHub";

const calls: { url: string; method?: string; body?: any }[] = [];
let policy: Record<string, unknown>;

vi.mock("@builtpanel/api", () => ({
  apiFetch: async (url: string, opts?: any) => {
    calls.push({ url, method: opts?.method, body: opts?.body ? JSON.parse(opts.body) : undefined });
    if (url.startsWith("/api/v1/admin/domains?")) {
      return { items: [{ id: "d1", fqdn: "example.com", tenant_username: "alice", status: "active" }], total: 1 };
    }
    if (url === "/api/v1/admin/domains/d1/policy") {
      if (opts?.method === "PUT") policy = JSON.parse(opts.body);
      return policy;
    }
    return {};
  },
}));

// The tabs other than rate limiting are pages of their own, tested where they live.
vi.mock("../domains/AdminDomainsPage", () => ({ AdminDomainsPage: () => <div data-testid="the-domains-list" /> }));
vi.mock("../dns/DnsEditorPage", () => ({ DnsEditorPage: (p: any) => <div data-testid={`the-dns-${p.scope}`} /> }));
vi.mock("../vhost/VhostTemplatesPage", () => ({ VhostTemplatesPage: () => <div /> }));
vi.mock("../error-pages/ErrorPagesPage", () => ({ ErrorPagesPage: () => <div /> }));

describe("Domains (administrator)", () => {
  beforeEach(() => {
    calls.length = 0;
    policy = { headers: [{ name: "X-Test", value: "1" }], rate_limit_per_second: null };
  });

  it("shows one tab a page and asks the router to open another", () => {
    const onNavigate = vi.fn();
    render(<DomainsHub tab="dns" onNavigate={onNavigate} />);
    expect(screen.getByTestId("the-dns-admin")).toBeInTheDocument();
    expect(screen.getByTestId("domains-tab-dns")).toHaveAttribute("aria-selected", "true");
    fireEvent.click(screen.getByTestId("domains-tab-rate-limiting"));
    expect(onNavigate).toHaveBeenCalledWith("/domains/rate-limiting");
  });

  it("sets a domain's rate limit after the password, keeping its headers", async () => {
    render(
      <ToastProvider>
        <RateLimitsPage />
      </ToastProvider>,
    );
    await waitFor(() => expect(screen.getByTestId("rate-example.com")).toHaveTextContent("Off"));
    fireEvent.click(screen.getByTestId("rate-edit-example.com"));
    fireEvent.change(screen.getByTestId("rate-input"), { target: { value: "20" } });
    fireEvent.change(screen.getByTestId("rate-password"), { target: { value: "secret" } });
    fireEvent.click(screen.getByTestId("rate-save"));
    await waitFor(() => expect(screen.getByTestId("rate-example.com")).toHaveTextContent("20"));
    const sudo = calls.findIndex((c) => c.url === "/api/v1/auth/sudo");
    const put = calls.findIndex((c) => c.method === "PUT");
    expect(sudo).toBeGreaterThanOrEqual(0);
    expect(put).toBeGreaterThan(sudo);
    expect(calls[put].body).toEqual({ headers: [{ name: "X-Test", value: "1" }], rate_limit_per_second: 20 });
  });
});

describe("zone template text", () => {
  it("reads what it writes, priorities of MX included", () => {
    const records = [
      { name: "@", type: "A", content: "{{ipv4}}", ttl: 3600, priority: null },
      { name: "@", type: "MX", content: "mail.{{domain}}.", ttl: 3600, priority: 10 },
      { name: "@", type: "TXT", content: '"v=spf1 a mx -all"', ttl: 300, priority: null },
    ];
    expect(textToLines(linesToText(records))).toEqual({ records, errors: [] });
  });

  it("skips notes and says which line is wrong", () => {
    const { records, errors } = textToLines("; a note\n\nwww 3600 CNAME {{domain}}.\nbad line\n");
    expect(records).toHaveLength(1);
    expect(errors[0]).toContain("line 4");
  });
});
