import React from "react";
import { describe, it, expect, vi, beforeEach } from "vitest";
import { render, screen, fireEvent, waitFor } from "@testing-library/react";
import { ServerUtilitiesPage } from "./ServerUtilitiesPage";
import { filterNavItems, registeredFrontendModules } from "../registry";

const mockApiFetch = vi.fn();
vi.mock("@builtpanel/api", () => ({
  apiFetch: (...args: any[]) => mockApiFetch(...args),
}));
vi.mock("@builtpanel/auth", () => ({
  useSession: () => ({ data: null, isLoading: false, hasPermission: () => true }),
}));
vi.mock("@tanstack/react-router", () => ({ useParams: () => ({}) }));
vi.mock("@builtpanel/i18n", () => ({
  useTranslation: () => ({
    t: (key: string, params?: Record<string, any>) =>
      params ? `${key} ${Object.entries(params).filter(([k]) => k !== "defaultValue").map(([k, v]) => `${k}=${v}`).join(" ")}` : key,
  }),
}));
const mockToast = vi.fn();
vi.mock("@builtpanel/ui", async () => {
  const actual = await vi.importActual<any>("@builtpanel/ui");
  return { ...actual, useToast: () => ({ toast: mockToast }) };
});

const NODES = { items: [{ id: "n1", name: "node1", status: "online" }] };
const HARDWARE = {
  uname: "Linux node1 6.8.0 #1 SMP x86_64 GNU/Linux",
  max_mhz: 2645.03,
  processors: [0, 1].map((i) => ({ index: i, vendor: "AuthenticAMD", model: "AMD EPYC Processor", mhz: 2645.03, cache_kib: 512 })),
  memory: { total: 16e9, used: 8e9, free: 1e9, shared: 2e8, buff_cache: 7e9, available: 6e9, swap_total: 4e9, swap_used: 1e9 },
  filesystems: [
    { source: "/dev/sda2", fstype: "ext4", mount: "/", size: 200e9, used: 170e9, available: 30e9, inodes_total: 13107200, inodes_used: 3516802 },
    { source: "tmpfs", fstype: "tmpfs", mount: "/run", size: 1.6e9, used: 1.2e7, available: 1.5e9, inodes_total: 1000, inodes_used: 10 },
  ],
  disks: [
    { name: "sda", kind: "disk", parent: null, size: 200e9, model: "QEMU HARDDISK" },
    { name: "sda1", kind: "part", parent: "sda", size: 1e6, model: "" },
    { name: "sr0", kind: "rom", parent: null, size: 0, model: "" },
  ],
};
const STATS = { cpu_percent: 12.5, cpu_cores_percent: [10, 15], load: [0.5, 0.4, 0.3], memory_total_bytes: 16e9, memory_used_bytes: 8e9, swap_total_bytes: 0, swap_used_bytes: 0 };

function route(map: Record<string, unknown>) {
  mockApiFetch.mockImplementation((path: string) => {
    for (const [prefix, value] of Object.entries(map)) {
      if (path.startsWith(prefix)) return Promise.resolve(typeof value === "function" ? (value as any)() : value);
    }
    return Promise.reject(new Error(`unexpected ${path}`));
  });
}

describe("Server utilities", () => {
  beforeEach(() => vi.clearAllMocks());

  it("the menu is one group whose items follow the administrator's rights", () => {
    const all = filterNavItems(registeredFrontendModules, { roles: ["super_admin"], permissions: ["*"], modules: [], features: ["all"] }, "admin");
    const group = all.find((i) => i.id === "server-utilities");
    expect(group?.children?.map((c) => c.id)).toEqual([
      "su-terminal", "su-cpu", "su-ram", "su-disk", "su-bandwidth", "su-reboot", "su-cron", "su-contacts", "su-notices", "su-info", "su-news", "su-mail",
    ]);
    const reader = filterNavItems(registeredFrontendModules, { roles: [], permissions: ["admin.server.read"], modules: [], features: ["all"] }, "admin");
    const limited = reader.find((i) => i.id === "server-utilities");
    expect(limited?.children?.map((c) => c.id)).toEqual(["su-cpu", "su-ram", "su-disk", "su-info"]);
    expect(limited?.href).toBe("/admin/server-utilities/cpu");
    const none = filterNavItems(registeredFrontendModules, { roles: [], permissions: ["dashboard.read"], modules: [], features: ["all"] }, "admin");
    expect(none.find((i) => i.id === "server-utilities")).toBeUndefined();
  });

  it("CPU shows the model, the cores and the use", async () => {
    route({ "/api/v1/admin/nodes/n1/server/hardware": HARDWARE, "/api/v1/admin/nodes/n1/server/stats": STATS, "/api/v1/admin/nodes": NODES });
    render(<ServerUtilitiesPage tool="cpu" />);
    await waitFor(() => expect(screen.getByTestId("su-cpu-info")).toBeInTheDocument());
    expect(screen.getByText("AMD EPYC Processor")).toBeInTheDocument();
    expect(screen.getByText("2645.03 MHz")).toBeInTheDocument();
    expect(screen.getByText("512 KB")).toBeInTheDocument();
    expect(screen.getByText("12.5% / 100%")).toBeInTheDocument();
  });

  it("Disk shows the root file system, its inodes and every mount", async () => {
    route({ "/api/v1/admin/nodes/n1/server/hardware": HARDWARE, "/api/v1/admin/nodes": NODES });
    render(<ServerUtilitiesPage tool="disk" />);
    await waitFor(() => expect(screen.getByTestId("su-filesystems")).toBeInTheDocument());
    expect(screen.getByText("/dev/sda2")).toBeInTheDocument();
    expect(screen.getByText("/run")).toBeInTheDocument();
    expect(screen.getAllByText("85%").length).toBe(2);
    expect(screen.getByText("3,516,802 / 13,107,200")).toBeInTheDocument();
  });

  it("Server information lists processors, memory, disks and the system", async () => {
    route({ "/api/v1/admin/nodes/n1/server/hardware": HARDWARE, "/api/v1/admin/nodes": NODES });
    render(<ServerUtilitiesPage tool="info" />);
    await waitFor(() => expect(screen.getByTestId("su-info-system")).toBeInTheDocument());
    expect(screen.getAllByText(/serverUtilities.info.processor #/)).toHaveLength(2);
    expect(screen.getByText(HARDWARE.uname)).toBeInTheDocument();
    expect(screen.getByText("sda")).toBeInTheDocument();
    expect(screen.getByText(/sda1/)).toBeInTheDocument();
    expect(screen.getByText(/serverUtilities.info.optical/)).toBeInTheDocument();
  });

  it("Bandwidth draws the month and saves the limits", async () => {
    const days = Array.from({ length: 31 }, (_, i) => ({ day: i + 1, received_bytes: i === 0 ? 2e9 : 0, sent_bytes: i === 0 ? 3e9 : 0 }));
    route({
      "/api/v1/admin/usage/nodes/n1/bandwidth": () => ({ month: "2026-12", days, received_bytes: 2e9, sent_bytes: 3e9, total_gb: null, alert_gb: null }),
      "/api/v1/admin/nodes": NODES,
    });
    render(<ServerUtilitiesPage tool="bandwidth" />);
    await waitFor(() => expect(screen.getByTestId("su-bandwidth-chart")).toBeInTheDocument());
    expect(screen.getAllByText("5.00 GB").length).toBeGreaterThan(0);
    fireEvent.change(screen.getByTestId("su-bw-total"), { target: { value: "500" } });
    fireEvent.change(screen.getByTestId("su-bw-alert"), { target: { value: "400" } });
    fireEvent.click(screen.getByTestId("su-bw-save"));
    await waitFor(() =>
      expect(mockApiFetch).toHaveBeenCalledWith("/api/v1/admin/usage/nodes/n1/bandwidth", {
        method: "PUT",
        body: JSON.stringify({ total_gb: 500, alert_gb: 400 }),
      }),
    );
    // A number out of range is not sent.
    mockApiFetch.mockClear();
    fireEvent.change(screen.getByTestId("su-bw-total"), { target: { value: "0" } });
    fireEvent.click(screen.getByTestId("su-bw-save"));
    expect(mockApiFetch).not.toHaveBeenCalledWith("/api/v1/admin/usage/nodes/n1/bandwidth", expect.objectContaining({ method: "PUT" }));
  });

  it("Cron lists an account's jobs and adds one for it", async () => {
    route({
      "/api/v1/admin/users": { items: [{ username: "alice", tenant: { id: "t1", username: "alice", node_name: "node1" } }, { username: "admin2", tenant: null }] },
      "/api/v1/admin/tenants/t1/cron-jobs": { items: [{ id: "j1", name: "Backup", schedule: "30 2 * * *", command: "php backup.php", enabled: true, timeout_seconds: 300 }] },
    });
    render(<ServerUtilitiesPage tool="cron" />);
    await waitFor(() => expect(screen.getByText("php backup.php")).toBeInTheDocument());
    expect(screen.getByTestId("su-cron-user")).toHaveValue("t1");
    fireEvent.click(screen.getByTestId("su-cron-add"));
    fireEvent.change(screen.getByTestId("su-cron-name"), { target: { value: "Clean" } });
    fireEvent.change(screen.getByTestId("su-cron-command"), { target: { value: "php clean.php" } });
    fireEvent.click(screen.getByTestId("su-cron-save"));
    await waitFor(() =>
      expect(mockApiFetch).toHaveBeenCalledWith("/api/v1/admin/tenants/t1/cron-jobs", {
        method: "POST",
        body: JSON.stringify({ name: "Clean", schedule: "0 * * * *", command: "php clean.php", timeout_seconds: 300, enabled: true }),
      }),
    );
  });

  it("Notices are worded by kind and can be hidden", async () => {
    route({
      "/api/v1/admin/notices/dismiss": {},
      "/api/v1/admin/notices": { items: [{ key: "disk_high:n1", kind: "disk_high", severity: "critical", node_id: "n1", node_name: "node1", value: 96, text: "x" }], dismissed: 0 },
    });
    render(<ServerUtilitiesPage tool="notices" />);
    await waitFor(() => expect(screen.getByText("serverUtilities.notices.kinds.disk_high node=node1 value=96 detail=")).toBeInTheDocument());
    fireEvent.click(screen.getByText("serverUtilities.notices.dismiss"));
    await waitFor(() =>
      expect(mockApiFetch).toHaveBeenCalledWith("/api/v1/admin/notices/dismiss", { method: "POST", body: JSON.stringify({ key: "disk_high:n1", days: 7 }) }),
    );
  });

  it("Mail preferences offer only what an event can do and save the choice", async () => {
    route({
      "/api/v1/admin/notifications/mail-preferences": {
        items: [
          { event_type: "backup_failed", for_clients: true, for_admins: true, to_clients: true, to_admins: true },
          { event_type: "node_offline", for_clients: false, for_admins: true, to_clients: true, to_admins: true },
        ],
      },
    });
    render(<ServerUtilitiesPage tool="mail" />);
    await waitFor(() => expect(screen.getByTestId("su-mail-table")).toBeInTheDocument());
    expect(screen.queryByLabelText("node_offline to_clients")).toBeNull();
    fireEvent.click(screen.getByLabelText("backup_failed to_clients"));
    fireEvent.click(screen.getByTestId("su-mail-save"));
    await waitFor(() => {
      const put = mockApiFetch.mock.calls.find(([, o]) => o?.method === "PUT");
      expect(JSON.parse(put![1].body).items[0]).toMatchObject({ event_type: "backup_failed", to_clients: false, to_admins: true });
    });
  });

  it("News shows the releases as text", async () => {
    route({
      "/api/v1/admin/news": {
        current_version: "0.1.32",
        items: [{ version: "0.1.32", title: "Built Panel 0.1.32", published_at: "2026-11-30T16:29:55Z", notes: "- <b>bold</b> fix", url: "https://github.com/o/r/releases/tag/v0.1.32", installed: true }],
      },
    });
    render(<ServerUtilitiesPage tool="news" />);
    await waitFor(() => expect(screen.getByText("Built Panel 0.1.32")).toBeInTheDocument());
    expect(screen.getByText("- <b>bold</b> fix")).toBeInTheDocument();
    expect(screen.getByText("serverUtilities.news.installed")).toBeInTheDocument();
  });

  it("the terminal asks for the panel password before it shows the host key", async () => {
    route({
      "/api/v1/auth/sudo": {},
      "/api/v1/admin/nodes/n1/terminal/host-key": { host: "203.0.113.5", port: 22, host_key_sha256: "SHA256:abc" },
      "/api/v1/admin/nodes": NODES,
    });
    render(<ServerUtilitiesPage tool="terminal" />);
    await waitFor(() => expect(screen.getByTestId("su-term-sudo")).toBeInTheDocument());
    fireEvent.change(screen.getByTestId("su-term-sudo"), { target: { value: "pw" } });
    fireEvent.click(screen.getByText("serverUtilities.terminal.continue"));
    await waitFor(() => expect(screen.getByTestId("su-term-hostkey")).toHaveTextContent("SHA256:abc"));
    expect(mockApiFetch).toHaveBeenCalledWith("/api/v1/auth/sudo", { method: "POST", body: JSON.stringify({ password: "pw" }) });
  });

  it("says why the servers could not be read instead of claiming there are none", async () => {
    mockApiFetch.mockImplementation(() => Promise.reject(Object.assign(new Error("Forbidden"), { code: "permission_denied", status: 403 })));
    render(<ServerUtilitiesPage tool="cpu" />);
    await waitFor(() =>
      expect(screen.getByText("serverUtilities.nodesFailed error=Forbidden (permission_denied)")).toBeInTheDocument(),
    );
  });

  it("points to the Nodes page when there is no server", async () => {
    route({ "/api/v1/admin/nodes": { items: [] } });
    render(<ServerUtilitiesPage tool="ram" />);
    await waitFor(() => expect(screen.getByText("serverUtilities.openNodes")).toHaveAttribute("href", "/nodes"));
  });
});
