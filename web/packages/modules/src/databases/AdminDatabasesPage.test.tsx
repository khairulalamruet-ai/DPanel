import React from "react";
import { describe, it, expect, vi, beforeEach } from "vitest";
import { render, screen, waitFor, fireEvent } from "@testing-library/react";
import { ToastProvider } from "@builtpanel/ui";
import { AdminDatabasesPage } from "./AdminDatabasesPage";

const calls: { url: string; method?: string }[] = [];
const mysql = [
  { id: "db_1", name: "alice_blog", engine: "mysql", status: "ready", size_bytes: 482_000, tables: 4, account_id: "t1", account: "alice", node: "n1" },
  { id: "db_2", name: "bob_shop", engine: "mysql", status: "ready", size_bytes: 5_300_000, tables: 56, account_id: "t2", account: "bob", node: "n1" },
  { id: "db_3", name: "alice_crm", engine: "mysql", status: "pending", size_bytes: 0, tables: null, account_id: "t1", account: "alice", node: "n1" },
];

vi.mock("@builtpanel/api", () => ({
  apiFetch: vi.fn(async (url: string, opts?: any) => {
    calls.push({ url, method: opts?.method });
    if (url === "/api/v1/admin/databases?engine=mysql") return { items: mysql, databases: 3, accounts: 2, size_bytes: 5_782_000 };
    if (url === "/api/v1/admin/databases?engine=postgres") return { items: [], databases: 0, accounts: 0, size_bytes: 0 };
    if (url === "/api/v1/admin/databases/servers")
      return {
        servers: [
          {
            slug: "mongodb",
            name: "MongoDB",
            logo_url: null,
            installed: true,
            installs: [{ id: "m1", name: "mongodb", status: "ready", version: "8.2.3", memory_mb: 512, account_id: "t1", account: "alice", node: "n1" }],
          },
          { slug: "redis", name: "Redis", logo_url: null, installed: true, installs: [] },
        ],
      };
    if (url.endsWith("/studio")) return { type: "tables", tables: [{ name: "posts", kind: "table", rows: 3, size_bytes: 16384 }] };
    if (url.endsWith("/studio-link")) return { url: "https://studio.example.com/alice/?bpsignon=t0k", expires_at: "2026-12-01T00:00:00Z" };
    throw new Error(`unexpected ${url}`);
  }),
}));

const renderPage = () =>
  render(
    <ToastProvider>
      <AdminDatabasesPage />
    </ToastProvider>,
  );

describe("Databases (administrator)", () => {
  beforeEach(() => {
    calls.length = 0;
  });

  it("lists every account's MariaDB databases with owner, type, tables and size", async () => {
    renderPage();
    await waitFor(() => expect(screen.getByTestId("db-row-alice_blog")).toBeInTheDocument());
    expect(screen.getByTestId("db-summary")).toHaveTextContent("3 databases across 2 users");
    const row = screen.getByTestId("db-row-bob_shop");
    expect(row).toHaveTextContent("bob");
    expect(row).toHaveTextContent("MariaDB");
    expect(row).toHaveTextContent("56");
    // Not ready yet: no studio.
    expect(screen.getByTestId("db-studio-alice_crm")).toBeDisabled();
  });

  it("searches by name or owner and sorts by size", async () => {
    renderPage();
    await waitFor(() => expect(screen.getByTestId("db-row-alice_blog")).toBeInTheDocument());
    fireEvent.change(screen.getByTestId("db-search"), { target: { value: "bob" } });
    expect(screen.queryByTestId("db-row-alice_blog")).toBeNull();
    expect(screen.getByTestId("db-row-bob_shop")).toBeInTheDocument();
    fireEvent.change(screen.getByTestId("db-search"), { target: { value: "" } });
    fireEvent.click(screen.getByTestId("sort-size_bytes"));
    fireEvent.click(screen.getByTestId("sort-size_bytes"));
    const names = screen.getAllByTestId(/^db-row-/).map((r) => r.getAttribute("data-testid"));
    expect(names[0]).toBe("db-row-bob_shop");
  });

  it("opens the account's Tabularis studio in a new tab through a one-time link", async () => {
    const tab = { opener: {}, location: { href: "" }, close: vi.fn() };
    const open = vi.spyOn(window, "open").mockReturnValue(tab as any);
    renderPage();
    await waitFor(() => expect(screen.getByTestId("db-studio-alice_blog")).toBeInTheDocument());
    fireEvent.click(screen.getByTestId("db-studio-alice_blog"));
    await waitFor(() => expect(tab.location.href).toBe("https://studio.example.com/alice/?bpsignon=t0k"));
    expect(open).toHaveBeenCalledWith("about:blank", "_blank");
    expect(tab.opener).toBeNull();
    expect(calls).toContainEqual({ url: "/api/v1/admin/databases/db_1/studio-link", method: "POST" });
    open.mockRestore();
  });

  it("opens a database in the quick table editor through the administrator's endpoint", async () => {
    renderPage();
    await waitFor(() => expect(screen.getByTestId("db-more-alice_blog")).toBeInTheDocument());
    fireEvent.click(screen.getByTestId("db-more-alice_blog"));
    fireEvent.click(screen.getByTestId("db-quick-alice_blog"));
    await waitFor(() => expect(screen.getByTestId("database-studio")).toBeInTheDocument());
    await waitFor(() => expect(calls.some((c) => c.url === "/api/v1/admin/databases/db_1/studio" && c.method === "POST")).toBe(true));
  });

  it("has a PostgreSQL tab and a tab for each installed database server", async () => {
    renderPage();
    fireEvent.click(screen.getByTestId("db-tab-postgres"));
    await waitFor(() => expect(screen.getByTestId("db-summary")).toHaveTextContent("0 databases"));
    await waitFor(() => expect(screen.getByTestId("db-tab-mongodb")).toBeInTheDocument());
    expect(screen.getByTestId("db-tab-redis")).toBeInTheDocument();
    fireEvent.click(screen.getByTestId("db-tab-mongodb"));
    expect(screen.getByTestId("server-row-alice-mongodb")).toHaveTextContent("MongoDB 8.2.3");
    expect(screen.getByTestId("server-summary")).toHaveTextContent("1 MongoDB servers across 1 users");
    fireEvent.click(screen.getByTestId("db-tab-redis"));
    expect(screen.getByText("No customer runs Redis yet.")).toBeInTheDocument();
  });
});
