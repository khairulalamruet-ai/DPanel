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

  it("says that the other panels come later", () => {
    render(<ImportPage source="plesk" />);
    expect(screen.getByTestId("import-coming")).toHaveTextContent("importMenu.coming name=Plesk");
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
});
