import React from "react";
import { describe, it, expect, vi, beforeEach } from "vitest";
import { render, screen, fireEvent, waitFor } from "@testing-library/react";
import { ImportPage } from "./ImportPage";
import { filterNavItems, registeredFrontendModules } from "../registry";

const mockApiFetch = vi.fn();
vi.mock("@builtpanel/api", () => ({
  apiFetch: (...args: any[]) => mockApiFetch(...args),
}));
vi.mock("@tanstack/react-router", () => ({ useParams: () => ({}) }));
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

const KEY = "SHA256:abcdefghijklmnopqrstuvwxyz0123456789ABCDEFG";

describe("Import menu", () => {
  beforeEach(() => {
    mockApiFetch.mockReset();
    mockToast.mockReset();
  });

  it("lists the eight panels under Import", () => {
    const all = filterNavItems(
      registeredFrontendModules,
      { roles: ["super_admin"], permissions: ["*"], modules: [], features: ["all"] },
      "admin",
    );
    const item = all.find((i) => i.id === "import");
    expect(item?.children?.map((c) => c.href)).toEqual([
      "/admin/import/webuzo",
      "/admin/import/cpanel",
      "/admin/import/cwp",
      "/admin/import/directadmin",
      "/admin/import/vestacp",
      "/admin/import/plesk",
      "/admin/import/interworx",
      "/admin/import/ispconfig",
    ]);
  });

  it("says that an unknown panel is not ready", () => {
    render(<ImportPage source="nope" />);
    expect(screen.getByTestId("import-coming")).toBeInTheDocument();
  });

  it("confirms the host key, lists the accounts and starts the import", async () => {
    mockApiFetch.mockImplementation(async (path: string, opts?: { body?: string }) => {
      const body = opts?.body ? JSON.parse(opts.body) : {};
      if (path.endsWith("/webuzo/scan")) {
        return body.host_key_sha256
          ? {
              host_key: KEY,
              confirmed: true,
              accounts: [
                { username: "alice_1", domain: "alice.com", plan: "Gold", owner: null, domains: 2, exists_here: false },
                { username: "bob", domain: "bob.com", plan: null, owner: "res", domains: 1, exists_here: true },
              ],
            }
          : { host_key: KEY, confirmed: false, accounts: [] };
      }
      if (path.endsWith("/webuzo/import")) return [{ id: "t1" }];
      if (path.endsWith("/migration/transfers")) return [];
      throw new Error(`unexpected ${path}`);
    });
    render(<ImportPage source="webuzo" />);
    fireEvent.change(screen.getByTestId("webuzo-host"), { target: { value: "203.0.113.9" } });
    fireEvent.change(screen.getByTestId("webuzo-password"), { target: { value: "secret" } });
    fireEvent.click(screen.getByTestId("webuzo-scan"));
    expect(await screen.findByTestId("webuzo-hostkey")).toHaveTextContent(KEY);
    expect(JSON.parse(mockApiFetch.mock.calls[0][1].body)).toEqual({
      host: "203.0.113.9",
      ssh_port: 22,
      password: "secret",
    });

    fireEvent.click(screen.getByTestId("webuzo-trust"));
    expect(await screen.findByTestId("webuzo-accounts")).toHaveTextContent("alice_1");
    expect(screen.getByText("importMenu.existsHere")).toBeInTheDocument();

    fireEvent.click(screen.getByTestId("webuzo-pick-alice_1"));
    fireEvent.click(screen.getByTestId("webuzo-import"));
    await waitFor(() => expect(mockApiFetch.mock.calls.some(([p]) => p.endsWith("/webuzo/import"))).toBe(true));
    const [, sent] = mockApiFetch.mock.calls.find(([p]) => p.endsWith("/webuzo/import"))!;
    expect(JSON.parse(sent.body)).toEqual({
      host: "203.0.113.9",
      ssh_port: 22,
      password: "secret",
      host_key_sha256: KEY,
      accounts: [{ username: "alice_1", tenant_username: "alice1", target_domain: "alice.com" }],
      on_conflict: "fail",
      dry_run: false,
    });
    // It moves to the logs.
    expect(await screen.findByTestId("import-logs")).toBeInTheDocument();
  });

  it("shows the log of a transfer", async () => {
    mockApiFetch.mockResolvedValue([
      {
        id: "t1",
        source_type: "webuzo",
        tenant_username: "alice",
        target_domain: "alice.com",
        dry_run: false,
        status: "completed",
        progress_percent: 100,
        current_step: "Import finished",
        steps: [],
        logs: ["Admin import started", "Dumping database: alice_wp"],
        created_at: "",
        updated_at: "",
      },
      { id: "t2", source_type: "cpanel", logs: [], status: "completed" },
    ]);
    render(<ImportPage source="webuzo" />);
    fireEvent.click(screen.getByTestId("import-tab-logs"));
    expect(await screen.findByTestId("import-log-text")).toHaveTextContent("Dumping database: alice_wp");
    expect(screen.queryByText("t2")).toBeNull();
  });

  it("has the cPanel tabs, scans with the WHM login and imports with the account's own login", async () => {
    mockApiFetch.mockImplementation(async (path: string, opts?: { body?: string }) => {
      if (path === "/api/v1/admin/plans") return { items: [{ id: "p1", name: "gold" }] };
      if (path.endsWith("/cpanel/scan")) return { host_key: KEY, confirmed: false, accounts: [] };
      if (path.endsWith("/cpanel/user-import")) return { id: "t1" };
      if (path.endsWith("/migration/transfers")) return opts?.body ? { id: "t2" } : [];
      throw new Error(`unexpected ${path}`);
    });
    render(<ImportPage source="cpanel" />);
    for (const tab of ["import", "enduser", "backup", "live", "logs"]) {
      expect(screen.getByTestId(`import-tab-${tab}`)).toBeInTheDocument();
    }
    fireEvent.change(screen.getByTestId("webuzo-host"), { target: { value: "cp.example.com" } });
    fireEvent.change(screen.getByTestId("webuzo-password"), { target: { value: "rootpw" } });
    fireEvent.click(screen.getByTestId("webuzo-scan"));
    await screen.findByTestId("webuzo-hostkey");
    expect(mockApiFetch.mock.calls[0][0]).toBe("/api/v1/admin/migration/cpanel/scan");
    expect(JSON.parse(mockApiFetch.mock.calls[0][1].body)).toMatchObject({ host: "cp.example.com", ssh_user: "root" });

    fireEvent.click(screen.getByTestId("import-tab-enduser"));
    fireEvent.change(screen.getByTestId("enduser-host"), { target: { value: "cp.example.com" } });
    fireEvent.change(screen.getByTestId("enduser-user"), { target: { value: "Alice" } });
    fireEvent.change(screen.getByTestId("enduser-password"), { target: { value: "pw" } });
    fireEvent.click(screen.getByTestId("plan-existing"));
    await waitFor(() => expect(screen.getByTestId("plan-select")).toHaveTextContent("gold"));
    fireEvent.change(screen.getByTestId("plan-select"), { target: { value: "p1" } });
    fireEvent.click(screen.getByTestId("enduser-start"));
    await waitFor(() => expect(mockApiFetch.mock.calls.some(([p]) => p.endsWith("/user-import"))).toBe(true));
    const [, sent] = mockApiFetch.mock.calls.find(([p]) => p.endsWith("/user-import"))!;
    expect(JSON.parse(sent.body)).toEqual({
      host: "cp.example.com",
      username: "alice",
      password: "pw",
      insecure_tls: false,
      on_conflict: "fail",
      account_plan_by_name: false,
      account_plan_id: "p1",
      dry_run: false,
    });
    expect(await screen.findByTestId("import-logs")).toBeInTheDocument();
  });

  it("imports a backup file with the backup's plan", async () => {
    mockApiFetch.mockImplementation(async (path: string, opts?: { body?: string }) => {
      if (path === "/api/v1/admin/plans") return { items: [] };
      if (path.endsWith("/migration/transfers")) return opts?.body ? { id: "t2" } : [];
      throw new Error(`unexpected ${path}`);
    });
    render(<ImportPage source="cpanel" />);
    fireEvent.click(screen.getByTestId("import-tab-backup"));
    fireEvent.change(screen.getByTestId("backup-file"), { target: { value: "cpmove-alice.tar.gz" } });
    fireEvent.change(screen.getByTestId("backup-user"), { target: { value: "alice" } });
    fireEvent.change(screen.getByTestId("backup-domain"), { target: { value: "Example.com" } });
    fireEvent.click(screen.getByTestId("backup-start"));
    await waitFor(() =>
      expect(mockApiFetch.mock.calls.some(([p, o]) => p.endsWith("/migration/transfers") && o?.method === "POST")).toBe(true),
    );
    const [, sent] = mockApiFetch.mock.calls.find(([p, o]) => p.endsWith("/migration/transfers") && o?.method === "POST")!;
    expect(JSON.parse(sent.body)).toEqual({
      backup_file: "cpmove-alice.tar.gz",
      tenant_username: "alice",
      target_domain: "example.com",
      on_conflict: "fail",
      account_plan_by_name: true,
      source_type: "cpanel",
      dry_run: false,
    });
  });

  it("says live transfer is not offered", () => {
    render(<ImportPage source="cpanel" />);
    fireEvent.click(screen.getByTestId("import-tab-live"));
    expect(screen.getByTestId("import-live")).toHaveTextContent("importMenu.noLive");
  });

  it("fetches CWP accounts with the root login", async () => {
    mockApiFetch.mockResolvedValue({ host_key: KEY, confirmed: false, accounts: [] });
    render(<ImportPage source="cwp" />);
    expect(screen.queryByTestId("import-tab-enduser")).toBeNull();
    expect(screen.getByTestId("import-tab-logs")).toBeInTheDocument();
    expect(screen.getByTestId("webuzo-scan")).toHaveTextContent("importMenu.fetchAccounts");
    fireEvent.change(screen.getByTestId("webuzo-host"), { target: { value: "cwp.example.com" } });
    fireEvent.change(screen.getByTestId("webuzo-password"), { target: { value: "pw" } });
    fireEvent.click(screen.getByTestId("webuzo-scan"));
    await screen.findByTestId("webuzo-hostkey");
    expect(mockApiFetch.mock.calls[0][0]).toBe("/api/v1/admin/migration/cwp/scan");
    expect(JSON.parse(mockApiFetch.mock.calls[0][1].body)).toEqual({
      host: "cwp.example.com",
      ssh_port: 22,
      ssh_user: "root",
      password: "pw",
    });
  });

  it("scans a DirectAdmin server", async () => {
    mockApiFetch.mockResolvedValue({ host_key: KEY, confirmed: false, accounts: [] });
    render(<ImportPage source="directadmin" />);
    expect(screen.getByTestId("webuzo-scan")).toHaveTextContent("importMenu.scanDa");
    fireEvent.change(screen.getByTestId("webuzo-host"), { target: { value: "da.example.com" } });
    fireEvent.change(screen.getByTestId("webuzo-password"), { target: { value: "pw" } });
    fireEvent.click(screen.getByTestId("webuzo-scan"));
    await screen.findByTestId("webuzo-hostkey");
    expect(mockApiFetch.mock.calls[0][0]).toBe("/api/v1/admin/migration/directadmin/scan");
  });

  it("imports a DirectAdmin account with its own login, from a backup already there", async () => {
    mockApiFetch.mockImplementation(async (path: string, opts?: { body?: string }) => {
      if (path === "/api/v1/admin/plans") return { items: [] };
      if (path.endsWith("/user-import")) return { id: "t3" };
      if (path.endsWith("/migration/transfers")) return [];
      throw new Error(`unexpected ${path} ${opts?.body ?? ""}`);
    });
    render(<ImportPage source="directadmin" />);
    fireEvent.click(screen.getByTestId("import-tab-enduser"));
    expect(screen.getByTestId("directadmin-enduser")).toHaveTextContent("importMenu.daHostRequired");
    fireEvent.change(screen.getByTestId("enduser-host"), { target: { value: "da.example.com" } });
    fireEvent.change(screen.getByTestId("enduser-user"), { target: { value: "alice" } });
    fireEvent.change(screen.getByTestId("enduser-password"), { target: { value: "pw" } });
    fireEvent.click(screen.getByTestId("enduser-existing"));
    fireEvent.click(screen.getByTestId("enduser-start"));
    await waitFor(() => expect(mockApiFetch.mock.calls.some(([p]) => p.endsWith("/user-import"))).toBe(true));
    const [path, sent] = mockApiFetch.mock.calls.find(([p]) => p.endsWith("/user-import"))!;
    expect(path).toBe("/api/v1/admin/migration/directadmin/user-import");
    expect(JSON.parse(sent.body)).toEqual({
      use_existing_backup: true,
      host: "da.example.com",
      username: "alice",
      password: "pw",
      insecure_tls: false,
      on_conflict: "fail",
      account_plan_by_name: true,
      dry_run: false,
    });
  });

  it("imports a DirectAdmin backup file without a name or domain", async () => {
    mockApiFetch.mockImplementation(async (path: string, opts?: { body?: string }) => {
      if (path === "/api/v1/admin/plans") return { items: [] };
      if (path.endsWith("/migration/transfers")) return opts?.body ? { id: "t4" } : [];
      throw new Error(`unexpected ${path}`);
    });
    render(<ImportPage source="directadmin" />);
    fireEvent.click(screen.getByTestId("import-tab-backup"));
    fireEvent.change(screen.getByTestId("backup-file"), { target: { value: "user.admin.alice.tar.zst" } });
    fireEvent.click(screen.getByTestId("plan-default"));
    fireEvent.click(screen.getByTestId("backup-start"));
    await waitFor(() =>
      expect(mockApiFetch.mock.calls.some(([p, o]) => p.endsWith("/migration/transfers") && o?.method === "POST")).toBe(true),
    );
    const [, sent] = mockApiFetch.mock.calls.find(([p, o]) => p.endsWith("/migration/transfers") && o?.method === "POST")!;
    expect(JSON.parse(sent.body)).toEqual({
      backup_file: "user.admin.alice.tar.zst",
      tenant_username: "",
      target_domain: "",
      on_conflict: "fail",
      account_plan_by_name: false,
      source_type: "directadmin",
      dry_run: false,
    });
  });

  it("scans a VestaCP server with the root login", async () => {
    mockApiFetch.mockResolvedValue({ host_key: KEY, confirmed: false, accounts: [] });
    render(<ImportPage source="vestacp" />);
    expect(screen.getByTestId("import-tab-import")).toHaveTextContent("importMenu.tabServer");
    expect(screen.getByTestId("import-tab-logs")).toBeInTheDocument();
    expect(screen.queryByTestId("import-tab-enduser")).toBeNull();
    expect(screen.getByTestId("webuzo-scan")).toHaveTextContent("importMenu.scanUsers");
    fireEvent.change(screen.getByTestId("webuzo-host"), { target: { value: "vesta.example.com" } });
    fireEvent.change(screen.getByTestId("webuzo-password"), { target: { value: "pw" } });
    fireEvent.click(screen.getByTestId("webuzo-scan"));
    await screen.findByTestId("webuzo-hostkey");
    expect(mockApiFetch.mock.calls[0][0]).toBe("/api/v1/admin/migration/vestacp/scan");
    expect(JSON.parse(mockApiFetch.mock.calls[0][1].body)).toEqual({
      host: "vesta.example.com",
      ssh_port: 22,
      ssh_user: "root",
      password: "pw",
    });
  });

  it("scans a Plesk server", async () => {
    mockApiFetch.mockResolvedValue({ host_key: KEY, confirmed: false, accounts: [] });
    render(<ImportPage source="plesk" />);
    expect(screen.getByTestId("import-tab-import")).toHaveTextContent("importMenu.tabMultiple");
    expect(screen.getByTestId("import-tab-logs")).toBeInTheDocument();
    expect(screen.getByTestId("webuzo-scan")).toHaveTextContent("importMenu.scanPlesk");
    fireEvent.change(screen.getByTestId("webuzo-host"), { target: { value: "plesk.example.com" } });
    fireEvent.change(screen.getByTestId("webuzo-password"), { target: { value: "pw" } });
    fireEvent.change(screen.getByTestId("webuzo-port"), { target: { value: "2222" } });
    fireEvent.click(screen.getByTestId("webuzo-scan"));
    await screen.findByTestId("webuzo-hostkey");
    expect(mockApiFetch.mock.calls[0][0]).toBe("/api/v1/admin/migration/plesk/scan");
    expect(JSON.parse(mockApiFetch.mock.calls[0][1].body)).toEqual({
      host: "plesk.example.com",
      ssh_port: 2222,
      ssh_user: "root",
      password: "pw",
    });
  });

  it("scans an ISPConfig server with the root password only", async () => {
    mockApiFetch.mockResolvedValue({ host_key: KEY, confirmed: false, accounts: [] });
    render(<ImportPage source="ispconfig" />);
    expect(screen.getByTestId("import-tab-import")).toHaveTextContent("importMenu.tabMultiple");
    expect(screen.queryByTestId("cpanel-user")).toBeNull();
    expect(screen.getByText("importMenu.rootPasswordRequired")).toBeInTheDocument();
    expect(screen.getByTestId("webuzo-scan")).toHaveTextContent("importMenu.scanIsp");
    fireEvent.change(screen.getByTestId("webuzo-host"), { target: { value: "isp.example.com" } });
    fireEvent.change(screen.getByTestId("webuzo-password"), { target: { value: "pw" } });
    fireEvent.click(screen.getByTestId("webuzo-scan"));
    await screen.findByTestId("webuzo-hostkey");
    expect(mockApiFetch.mock.calls[0][0]).toBe("/api/v1/admin/migration/ispconfig/scan");
    expect(JSON.parse(mockApiFetch.mock.calls[0][1].body)).toMatchObject({
      host: "isp.example.com",
      ssh_port: 22,
      password: "pw",
    });
  });

  it("scans an InterWorx server", async () => {
    mockApiFetch.mockResolvedValue({ host_key: KEY, confirmed: false, accounts: [] });
    render(<ImportPage source="interworx" />);
    expect(screen.getByTestId("import-tab-import")).toHaveTextContent("importMenu.tabMultiple");
    expect(screen.getByTestId("webuzo-scan")).toHaveTextContent("importMenu.scanIw");
    fireEvent.change(screen.getByTestId("webuzo-host"), { target: { value: "iw.example.com" } });
    fireEvent.change(screen.getByTestId("webuzo-password"), { target: { value: "pw" } });
    fireEvent.click(screen.getByTestId("webuzo-scan"));
    await screen.findByTestId("webuzo-hostkey");
    expect(mockApiFetch.mock.calls[0][0]).toBe("/api/v1/admin/migration/interworx/scan");
  });
});
