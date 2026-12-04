import React from "react";
import { describe, it, expect, vi, beforeEach } from "vitest";
import { render, screen, fireEvent, waitFor, within } from "@testing-library/react";
import { ApiCredentialsPage } from "./ApiCredentialsPage";
import { clientConfig, parseIps } from "./api";
import { filterNavItems, registeredFrontendModules } from "../registry";

const mockApiFetch = vi.fn();
vi.mock("@builtpanel/api", () => ({
  apiFetch: (...args: any[]) => mockApiFetch(...args),
}));
vi.mock("@tanstack/react-router", () => ({ useParams: () => ({}) }));
const perms = { admin: true };
vi.mock("@builtpanel/auth", () => ({
  useSession: () => ({
    data: { user: { username: "owner" } },
    hasPermission: () => perms.admin,
  }),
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

const TOOLS = {
  mcp_enabled: true,
  mcp_path: "/api/v1/mcp",
  tools: [
    { name: "listDomains", method: "GET", path: "/api/v1/domains", category: "domains", description: "List the domains", changes: false },
    { name: "createDomain", method: "POST", path: "/api/v1/domains", category: "domains", description: "Add a domain", changes: true },
    { name: "listDatabases", method: "GET", path: "/api/v1/databases", category: "databases", description: "List the databases", changes: false },
  ],
};
const KEY = {
  id: "k1",
  kind: "api",
  name: "billing",
  prefix: "bpk_AbCd",
  all_tools: false,
  tools: ["listDomains"],
  allowed_ips: ["203.0.113.5"],
  created_at: "2026-12-01T10:00:00Z",
  last_used_at: null,
  expires_at: null,
};

function backend(extra?: (path: string, opts: any) => any) {
  const calls: Array<{ path: string; method: string; body: any }> = [];
  mockApiFetch.mockImplementation(async (path: string, opts: any = {}) => {
    const method = opts.method ?? "GET";
    const body = opts.body ? JSON.parse(opts.body) : undefined;
    calls.push({ path, method, body });
    const answer = extra?.(path, { ...opts, method, body });
    if (answer !== undefined) return answer;
    if (path === "/api/v1/account/api-tools") return TOOLS;
    if (path === "/api/v1/account/api-keys" && method === "GET") {
      return { keys: opts.params?.kind === "mcp" ? [] : [KEY] };
    }
    if (path === "/api/v1/account/api-keys" && method === "POST") {
      return { key: { ...KEY, id: "k2", kind: body.kind, name: body.name }, secret: "bpk_SECRETSECRET" };
    }
    if (path.endsWith("/delete")) return { deleted: body.ids.length };
    return {};
  });
  return calls;
}

describe("API Credentials", () => {
  beforeEach(() => {
    mockApiFetch.mockReset();
    mockToast.mockReset();
    perms.admin = true;
    vi.spyOn(window, "confirm").mockReturnValue(true);
  });

  it("puts API Keys and MCP Configuration under one menu", () => {
    const all = filterNavItems(
      registeredFrontendModules,
      { roles: ["super_admin"], permissions: ["*"], modules: [], features: ["all"] },
      "admin",
    );
    const item = all.find((i) => i.id === "api-credentials");
    expect(item?.children?.map((c) => c.href)).toEqual(["/api-credentials/keys", "/api-credentials/mcp"]);
  });

  it("lists the keys with their addresses and actions", async () => {
    backend();
    render(<ApiCredentialsPage tab="keys" />);
    const row = await screen.findByTestId("key-row");
    expect(within(row).getByText("owner")).toBeInTheDocument();
    expect(within(row).getByText("bpk_AbCd…")).toBeInTheDocument();
    expect(within(row).getByText("203.0.113.5")).toBeInTheDocument();
    expect(within(row).getByText("apiKeys.someActs n=1")).toBeInTheDocument();
    expect(within(row).getByText("billing")).toBeInTheDocument();
  });

  it("adds a key, asks for the password when needed and shows the key once", async () => {
    let asked = false;
    const calls = backend((path, opts) => {
      if (path === "/api/v1/account/api-keys" && opts.method === "POST" && !asked) {
        asked = true;
        throw Object.assign(new Error("reauth"), { status: 403, code: "reauth_required" });
      }
      return undefined;
    });
    render(<ApiCredentialsPage tab="keys" />);
    await screen.findByTestId("key-row");
    fireEvent.click(screen.getByTestId("add-key"));
    const dialog = screen.getByTestId("key-dialog");
    fireEvent.change(within(dialog).getByLabelText("apiKeys.colNotes"), { target: { value: "whmcs" } });
    fireEvent.change(within(dialog).getByLabelText("apiKeys.colIps"), { target: { value: "203.0.113.9, 10.0.0.0/8" } });
    fireEvent.click(screen.getByTestId("save-key"));

    const pw = await screen.findByTestId("password-dialog");
    fireEvent.change(within(pw).getByLabelText("apiKeys.password"), { target: { value: "hunter2" } });
    fireEvent.click(within(pw).getByText("apiKeys.confirm"));

    expect(await screen.findByTestId("new-secret")).toHaveTextContent("apiKeys.secretOnce");
    expect(screen.getByDisplayValue("bpk_SECRETSECRET")).toBeInTheDocument();
    expect(calls.find((c) => c.path === "/api/v1/auth/sudo")?.body).toEqual({ password: "hunter2" });
    const made = calls.filter((c) => c.path === "/api/v1/account/api-keys" && c.method === "POST");
    expect(made).toHaveLength(2);
    expect(made[1].body).toMatchObject({
      kind: "api",
      name: "whmcs",
      all_tools: true,
      allowed_ips: ["203.0.113.9", "10.0.0.0/8"],
    });
  });

  it("deletes the selected keys", async () => {
    const calls = backend();
    render(<ApiCredentialsPage tab="keys" />);
    const row = await screen.findByTestId("key-row");
    expect(screen.getByTestId("delete-selected")).toBeDisabled();
    fireEvent.click(within(row).getByLabelText("billing"));
    fireEvent.click(screen.getByTestId("delete-selected"));
    await waitFor(() => expect(calls.some((c) => c.path.endsWith("/delete"))).toBe(true));
    expect(calls.find((c) => c.path.endsWith("/delete"))?.body).toEqual({ ids: ["k1"] });
  });

  it("generates an MCP key with the chosen tools and gives the client settings", async () => {
    const calls = backend();
    render(<ApiCredentialsPage tab="mcp" />);
    expect(await screen.findByTestId("mcp-status")).toHaveTextContent("apiKeys.mcpOn");
    expect(screen.getByDisplayValue(`${window.location.origin}/api/v1/mcp`)).toBeInTheDocument();
    expect(screen.getByTestId("tool-count")).toHaveTextContent("n=0 total=3");
    expect(screen.getByTestId("generate-key")).toBeDisabled();

    fireEvent.change(screen.getByLabelText("apiKeys.searchTools"), { target: { value: "domain" } });
    fireEvent.click(screen.getByText("apiKeys.selectAll"));
    expect(screen.getByTestId("tool-count")).toHaveTextContent("n=2 total=3");
    fireEvent.click(screen.getByLabelText("createDomain"));
    expect(screen.getByTestId("tool-count")).toHaveTextContent("n=1 total=3");

    mockApiFetch.mockClear();
    const after = backend((path, opts) =>
      path === "/api/v1/account/api-keys" && opts.method === "GET" && opts.params?.kind === "mcp"
        ? { keys: [{ ...KEY, id: "k2", kind: "mcp", name: "apiKeys.mcpDefaultName" }] }
        : undefined,
    );
    fireEvent.click(screen.getByTestId("generate-key"));
    const config = await screen.findByTestId("mcp-config");
    expect(config).toHaveTextContent("bpk_SECRETSECRET");
    expect(config).toHaveTextContent("apiKeys.secretOnce");
    expect(after.find((c) => c.method === "POST")?.body).toMatchObject({
      kind: "mcp",
      all_tools: false,
      tools: ["listDomains"],
    });
    expect(calls.length).toBeGreaterThan(0);
  });

  it("lets an administrator switch the MCP server off", async () => {
    const calls = backend();
    render(<ApiCredentialsPage tab="mcp" />);
    const sw = await screen.findByTestId("mcp-switch");
    fireEvent.click(within(sw).getByLabelText("apiKeys.disableGlobally"));
    fireEvent.click(within(sw).getByText("apiKeys.save"));
    await waitFor(() =>
      expect(calls.find((c) => c.path === "/api/v1/admin/api-keys/settings")?.body).toEqual({ mcp_enabled: false }),
    );
  });

  it("hides the switch from others", async () => {
    perms.admin = false;
    backend();
    render(<ApiCredentialsPage tab="mcp" />);
    await screen.findByTestId("mcp-status");
    expect(screen.queryByTestId("mcp-switch")).toBeNull();
  });

  it("writes client settings and reads address lists", () => {
    expect(JSON.parse(clientConfig("claude", "https://p.example/api/v1/mcp", "bpk_x"))).toEqual({
      mcpServers: {
        builtpanel: { type: "http", url: "https://p.example/api/v1/mcp", headers: { Authorization: "Bearer bpk_x" } },
      },
    });
    expect(clientConfig("cli", "https://p.example/api/v1/mcp")).toContain("Bearer <your MCP key>");
    expect(parseIps(" 1.2.3.4,\n2001:db8::/32  ")).toEqual(["1.2.3.4", "2001:db8::/32"]);
  });
});
