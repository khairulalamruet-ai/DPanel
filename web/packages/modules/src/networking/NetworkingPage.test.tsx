import React from "react";
import { describe, it, expect, vi, beforeEach } from "vitest";
import { render, screen, fireEvent, waitFor, within } from "@testing-library/react";
import { NetworkingPage } from "./NetworkingPage";
import { parsePairs } from "./api";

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
const IP1 = "aaaaaaaa-0000-0000-0000-000000000001";
const IP2 = "aaaaaaaa-0000-0000-0000-000000000002";
const IP6 = "aaaaaaaa-0000-0000-0000-000000000006";
const D1 = "22222222-2222-2222-2222-222222222222";
const D2 = "33333333-3333-3333-3333-333333333333";

const ip = (id: string, address: string, extra: Record<string, unknown> = {}) => ({
  id,
  node_id: NODE,
  node_name: "node1",
  address,
  family: address.includes(":") ? 6 : 4,
  prefix: address.includes(":") ? 64 : 24,
  interface: "eth0",
  kind: "shared",
  is_main: false,
  locked: false,
  enabled: true,
  note: "",
  origin: "detected",
  last_seen_at: 1,
  created_at: 1,
  domains: 0,
  accounts: 0,
  on_interface: true,
  configured: false,
  config_error: null,
  ...extra,
});

const IPS = {
  items: [
    ip(IP1, "203.0.113.7", { is_main: true, domains: 2, accounts: 1 }),
    ip(IP2, "203.0.113.8", { config_error: "no such interface" }),
    ip(IP6, "2001:db8::7", { is_main: true }),
  ],
};
const domain = (id: string, fqdn: string, kind = "primary") => ({
  domain_id: id,
  fqdn,
  kind,
  tenant_id: "t1",
  username: "alice",
  node_id: NODE,
  node_name: "node1",
  ipv4_id: null,
  ipv4: "203.0.113.7",
  ipv6_id: null,
  ipv6: "2001:db8::7",
});
const DOMAINS = { items: [domain(D1, "alice.com"), domain(D2, "blog.alice.com", "sub")], total: 2 };

type Handler = (path: string, init?: any) => unknown;
function routes(extra: Handler = () => undefined) {
  mockApiFetch.mockImplementation(async (path: string, init?: any) => {
    const special = extra(path, init);
    if (special !== undefined) {
      if (special instanceof Error) throw special;
      return special;
    }
    if (path === "/api/v1/admin/nodes") return { items: [{ id: NODE, name: "node1", status: "online" }] };
    if (path === "/api/v1/admin/ips" && !init?.method) return IPS;
    if (path === "/api/v1/admin/domain-ips" && !init?.method) return DOMAINS;
    if (path === `/api/v1/admin/nodes/${NODE}/resolvers` && !init?.method) return { servers: ["10.0.0.2"], via: "systemd-resolved" };
    throw new Error(`unexpected ${init?.method ?? "GET"} ${path}`);
  });
}

const sent = (path: string, method: string) => {
  const calls = mockApiFetch.mock.calls.filter(([p, init]) => p === path && init?.method === method);
  const last = calls[calls.length - 1];
  return last ? JSON.parse(last[1].body ?? "null") : undefined;
};

describe("parsePairs", () => {
  it("reads one move a line in any of the usual spellings", () => {
    expect(parsePairs("203.0.113.7 198.51.100.7\n\n 203.0.113.0/29 -> 198.51.100.0/29 \n2001:db8::7,2001:db8:1::7")).toEqual([
      { from: "203.0.113.7", to: "198.51.100.7" },
      { from: "203.0.113.0/29", to: "198.51.100.0/29" },
      { from: "2001:db8::7", to: "2001:db8:1::7" },
    ]);
  });
});

describe("NetworkingPage", () => {
  beforeEach(() => {
    mockApiFetch.mockReset();
    mockToast.mockReset();
  });

  it("lists the server's addresses and changes one", async () => {
    routes((path, init) => (path === `/api/v1/admin/ips/${IP2}` && init?.method === "PATCH" ? ip(IP2, "203.0.113.8", { is_main: true }) : undefined));
    render(<NetworkingPage />);
    const rows = await screen.findAllByTestId("net-ip-row");
    expect(rows).toHaveLength(3);
    expect(within(rows[0]).getByTestId("net-ip-main")).toBeTruthy();
    expect(within(rows[1]).getByTestId("net-ip-error").textContent).toBe("no such interface");
    expect(within(rows[0]).queryByTestId("net-ip-make-main")).toBeNull();
    fireEvent.click(within(rows[1]).getByTestId("net-ip-make-main"));
    await waitFor(() => expect(sent(`/api/v1/admin/ips/${IP2}`, "PATCH")).toEqual({ main: true }));
    expect(mockApiFetch.mock.calls.find(([p]) => p === "/api/v1/admin/ips")?.[1]).toEqual({ params: { node_id: NODE, q: undefined } });
  });

  it("removes the chosen addresses after the password is confirmed", async () => {
    let confirmed = false;
    routes((path, init) => {
      if (path === "/api/v1/auth/sudo") {
        confirmed = true;
        return {};
      }
      if (path === "/api/v1/admin/ips" && init?.method === "DELETE") {
        if (!confirmed) return Object.assign(new Error("reauth"), { status: 403, code: "reauth_required" });
        return { deleted: 1 };
      }
      return undefined;
    });
    render(<NetworkingPage />);
    await screen.findAllByTestId("net-ip-row");
    fireEvent.click(screen.getByLabelText("203.0.113.8"));
    fireEvent.click(screen.getByTestId("net-ips-delete"));
    const password = await screen.findByTestId("input-sudo-modal-password");
    fireEvent.change(password, { target: { value: "secret" } });
    fireEvent.submit(password.closest("form")!);
    await waitFor(() => expect(mockToast).toHaveBeenCalledWith(expect.objectContaining({ title: "networking.ips.deleted count=1" })));
    expect(sent("/api/v1/admin/ips", "DELETE")).toEqual({ ids: [IP2] });
  });

  it("adds addresses and asks the server to put them on its interface", async () => {
    routes((path, init) =>
      path === `/api/v1/admin/nodes/${NODE}/ips` && init?.method === "POST" ? { added: [ip("new", "203.0.113.20")], skipped: ["203.0.113.8"] } : undefined,
    );
    render(<NetworkingPage />);
    await screen.findAllByTestId("net-ip-row");
    fireEvent.click(screen.getByTestId("net-ips-add"));
    fireEvent.change(await screen.findByTestId("net-add-addresses"), { target: { value: "203.0.113.20\n203.0.113.8\n" } });
    fireEvent.change(screen.getByTestId("net-add-network"), { target: { value: "2001:db8:1::/64" } });
    fireEvent.change(screen.getByTestId("net-add-count"), { target: { value: "4" } });
    fireEvent.click(screen.getByTestId("net-add-configure"));
    fireEvent.click(screen.getByTestId("net-add-submit"));
    await waitFor(() =>
      expect(mockToast).toHaveBeenCalledWith(expect.objectContaining({ description: "networking.ips.added count=1 skipped=1" })),
    );
    expect(sent(`/api/v1/admin/nodes/${NODE}/ips`, "POST")).toEqual({
      addresses: ["203.0.113.20", "203.0.113.8"],
      generate_ipv6: { network: "2001:db8:1::/64", count: 4 },
      kind: "shared",
      configure: true,
    });
  });

  it("moves a domain to another address; its subdomain cannot be chosen on its own", async () => {
    routes((path, init) =>
      path === "/api/v1/admin/domain-ips" && init?.method === "PUT" ? { changed: [{ domain_id: D1, fqdn: "alice.com" }] } : undefined,
    );
    render(<NetworkingPage />);
    await screen.findAllByTestId("net-ip-row");
    fireEvent.click(screen.getByTestId("net-tab-domains"));
    const rows = await screen.findAllByTestId("net-domain-row");
    expect(within(rows[1]).queryByRole("checkbox")).toBeNull();
    expect(within(rows[1]).getByText("networking.domains.followsParent")).toBeTruthy();
    fireEvent.click(screen.getByLabelText("alice.com"));
    fireEvent.change(screen.getByTestId("net-domains-ipv4"), { target: { value: IP2 } });
    fireEvent.click(screen.getByTestId("net-domains-assign"));
    await waitFor(() => expect(mockToast).toHaveBeenCalledWith(expect.objectContaining({ title: "networking.domains.assigned count=1" })));
    expect(sent("/api/v1/admin/domain-ips", "PUT")).toEqual({ domain_ids: [D1], ipv4: IP2 });
  });

  it("previews a migration and then carries it out", async () => {
    const plan = (applied: boolean) => ({
      applied,
      zones: 2,
      moves: [
        { from: "203.0.113.7", to: "198.51.100.7", is_main: true, to_on_server: false, to_listed: false, domains: 3, accounts: ["alice", "bob"], records: 4, spf_records: 1 },
      ],
    });
    routes((path) => {
      if (path === "/api/v1/admin/ips/migrate/preview") return plan(false);
      if (path === "/api/v1/admin/ips/migrate") return plan(true);
      return undefined;
    });
    render(<NetworkingPage />);
    await screen.findAllByTestId("net-ip-row");
    fireEvent.click(screen.getByTestId("net-tab-migrate"));
    expect((screen.getByTestId("net-migrate-apply") as HTMLButtonElement).disabled).toBe(true);
    fireEvent.change(screen.getByTestId("net-migrate-pairs"), { target: { value: "203.0.113.7 198.51.100.7" } });
    fireEvent.click(screen.getByTestId("net-migrate-preview"));
    const move = await screen.findByTestId("net-migrate-move");
    expect(within(move).getByTestId("net-migrate-not-on-server")).toBeTruthy();
    expect(within(move).getByText("alice, bob")).toBeTruthy();
    expect(screen.getByText(/networking.migrate.recordCount records=4 spf=1/)).toBeTruthy();
    expect(sent("/api/v1/admin/ips/migrate/preview", "POST")).toEqual({ node_id: NODE, pairs: [{ from: "203.0.113.7", to: "198.51.100.7" }] });
    fireEvent.click(screen.getByTestId("net-migrate-apply"));
    await waitFor(() => expect(mockToast).toHaveBeenCalledWith(expect.objectContaining({ title: "networking.migrate.done count=1 zones=2" })));
    expect(screen.getByText(/networking.migrate.applied/)).toBeTruthy();
  });

  it("checks a host name, saves it, and saves resolvers", async () => {
    const check = {
      name: "srv.example.com",
      addresses: ["198.51.100.1"],
      points_here: false,
      reverse: [{ address: "203.0.113.7", names: [], matches: false }],
      warnings: ["srv.example.com points to 198.51.100.1, not to this server."],
    };
    routes((path, init) => {
      if (path === `/api/v1/admin/nodes/${NODE}/hostname/check`) return check;
      if (path === `/api/v1/admin/nodes/${NODE}/hostname` && init?.method === "PUT")
        return { name: "srv.example.com", previous: "old.example.com", mail_server_renamed: true, certificates_renamed: 2, check };
      if (path === `/api/v1/admin/nodes/${NODE}/resolvers` && init?.method === "PUT") return { servers: ["1.1.1.1", "9.9.9.9"], via: "systemd-resolved" };
      return undefined;
    });
    render(<NetworkingPage />);
    await screen.findAllByTestId("net-ip-row");
    fireEvent.click(screen.getByTestId("net-tab-server"));
    expect((await screen.findByTestId("net-resolvers-via")).textContent).toBe("networking.resolvers.via via=systemd-resolved");
    expect((screen.getByTestId("net-resolver-0") as HTMLInputElement).value).toBe("10.0.0.2");

    fireEvent.change(screen.getByTestId("net-hostname-input"), { target: { value: "srv.example.com" } });
    fireEvent.click(screen.getByTestId("net-hostname-check"));
    expect((await screen.findByTestId("net-hostname-warning")).textContent).toContain("not to this server");
    fireEvent.click(screen.getByTestId("net-hostname-save"));
    await waitFor(() =>
      expect(mockToast).toHaveBeenCalledWith(
        expect.objectContaining({
          title: "networking.hostname.saved name=srv.example.com",
          description: "networking.hostname.mailFollows networking.hostname.certsFollow count=2",
        }),
      ),
    );
    expect(sent(`/api/v1/admin/nodes/${NODE}/hostname`, "PUT")).toEqual({ name: "srv.example.com" });

    fireEvent.change(screen.getByTestId("net-resolver-0"), { target: { value: "1.1.1.1" } });
    fireEvent.change(screen.getByTestId("net-resolver-1"), { target: { value: " 9.9.9.9 " } });
    fireEvent.click(screen.getByTestId("net-resolvers-save"));
    await waitFor(() => expect(mockToast).toHaveBeenCalledWith(expect.objectContaining({ title: "networking.resolvers.saved" })));
    expect(sent(`/api/v1/admin/nodes/${NODE}/resolvers`, "PUT")).toEqual({ servers: ["1.1.1.1", "9.9.9.9"] });
  });

  it("shows why a resolver was refused", async () => {
    routes((path, init) =>
      path === `/api/v1/admin/nodes/${NODE}/resolvers` && init?.method === "PUT"
        ? Object.assign(new Error("Validation failed"), {
            status: 422,
            details: { errors: [{ field: "servers", code: "refused_by_node", message: "The server refused it: did not answer: 192.0.2.1." }] },
          })
        : undefined,
    );
    render(<NetworkingPage />);
    await screen.findAllByTestId("net-ip-row");
    fireEvent.click(screen.getByTestId("net-tab-server"));
    await screen.findByTestId("net-resolvers-via");
    fireEvent.change(screen.getByTestId("net-resolver-0"), { target: { value: "192.0.2.1" } });
    fireEvent.click(screen.getByTestId("net-resolvers-save"));
    await waitFor(() =>
      expect(mockToast).toHaveBeenCalledWith(
        expect.objectContaining({ variant: "destructive", description: expect.stringContaining("did not answer: 192.0.2.1") }),
      ),
    );
  });
});
