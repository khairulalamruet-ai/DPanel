import React, { useCallback, useEffect, useMemo, useState } from "react";
import { ArrowDown, ArrowUp, ArrowUpDown, Copy, Database, MoreHorizontal, RefreshCw, Search, Table2 } from "lucide-react";
import { Badge, Button, Input, Table, TableBody, TableCell, TableHead, TableHeader, TableRow, useToast } from "@builtpanel/ui";
import { apiFetch } from "@builtpanel/api";
import { useTranslation } from "@builtpanel/i18n";
import { formatBytes } from "./api";
import { DatabaseStudio, adminStudioLink, openTabularis } from "./studio";

/** `AdminDatabase`. */
export interface AdminDatabase {
  id: string;
  name: string;
  engine: "mysql" | "postgres";
  status: string;
  size_bytes: number;
  tables?: number | null;
  account_id: string;
  account: string;
  node: string;
}

/** `AdminDatabaseList`. */
export interface AdminDatabaseList {
  items: AdminDatabase[];
  databases: number;
  accounts: number;
  size_bytes: number;
}

/** `AdminDbInstall`. */
export interface AdminDbInstall {
  id: string;
  name: string;
  status: string;
  version: string;
  memory_mb: number;
  account_id: string;
  account: string;
  node: string;
}

/** `AdminDbServer`: a database server of the marketplace that is installed or run somewhere. */
export interface AdminDbServer {
  slug: string;
  name: string;
  logo_url?: string | null;
  installed: boolean;
  installs: AdminDbInstall[];
}

/** `mysql`, `postgres`, or the slug of a marketplace database server (`mongodb`, `redis`, ...). */
export type DbTab = string;
type SortKey = "name" | "account" | "tables" | "size_bytes";

const BUILT_IN: { key: DbTab; label: string }[] = [
  { key: "mysql", label: "MySQL" },
  { key: "postgres", label: "PostgreSQL" },
];

const ENGINE: Record<AdminDatabase["engine"], string> = { mysql: "MariaDB", postgres: "PostgreSQL" };

/**
 * Every account's databases for the administrator: MariaDB and PostgreSQL, and a tab of its own
 * for each database server of the marketplace that is installed or that an account runs.
 */
export function AdminDatabasesPage({ initialTab = "mysql" }: { initialTab?: DbTab }) {
  const { t } = useTranslation();
  const [tab, setTab] = useState<DbTab>(initialTab);
  const [studioDb, setStudioDb] = useState<AdminDatabase | null>(null);
  const [servers, setServers] = useState<AdminDbServer[]>([]);

  useEffect(() => {
    apiFetch<{ servers: AdminDbServer[] }>("/api/v1/admin/databases/servers")
      .then((r) => setServers(r.servers ?? []))
      .catch(() => setServers([]));
  }, []);

  const tabs = [...BUILT_IN, ...servers.map((s) => ({ key: s.slug, label: s.name }))];
  const server = servers.find((s) => s.slug === tab);

  if (studioDb) {
    return <DatabaseStudio admin database={studioDb} onClose={() => setStudioDb(null)} />;
  }

  return (
    <div className="space-y-6" data-testid="admin-databases-page">
      <nav className="-mx-1 flex gap-1 overflow-x-auto border-b" role="tablist" aria-label={t("adminDatabases.tabs", "Database servers")}>
        {tabs.map((x) => {
          const active = x.key === tab;
          return (
            <button
              key={x.key}
              type="button"
              role="tab"
              aria-selected={active}
              data-testid={`db-tab-${x.key}`}
              onClick={() => setTab(x.key)}
              className={`shrink-0 border-b-2 px-3 py-2.5 text-sm font-medium transition-colors ${
                active ? "border-primary text-primary" : "border-transparent text-muted-foreground hover:text-foreground"
              }`}
            >
              {x.label}
            </button>
          );
        })}
      </nav>
      <div role="tabpanel">
        {server ? (
          <ServerTab key={server.slug} server={server} />
        ) : (
          <SqlTab key={tab} engine={tab === "postgres" ? "postgres" : "mysql"} onOpen={setStudioDb} />
        )}
      </div>
    </div>
  );
}

function SqlTab({ engine, onOpen }: { engine: "mysql" | "postgres"; onOpen: (db: AdminDatabase) => void }) {
  const { t } = useTranslation();
  const { toast } = useToast();
  const [data, setData] = useState<AdminDatabaseList | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [search, setSearch] = useState("");
  const [sort, setSort] = useState<{ key: SortKey; desc: boolean }>({ key: "name", desc: false });
  const [menu, setMenu] = useState<string | null>(null);

  const load = useCallback(async () => {
    setError(null);
    try {
      setData(await apiFetch<AdminDatabaseList>(`/api/v1/admin/databases?engine=${engine}`));
    } catch (err: any) {
      setError(err?.message || t("adminDatabases.loadFailed", "The databases could not be loaded."));
    }
  }, [engine, t]);

  useEffect(() => {
    void load();
  }, [load]);

  const rows = useMemo(() => {
    const q = search.trim().toLowerCase();
    const list = (data?.items ?? []).filter((d) => !q || d.name.toLowerCase().includes(q) || d.account.toLowerCase().includes(q));
    const value = (d: AdminDatabase) => (sort.key === "tables" ? (d.tables ?? -1) : d[sort.key]);
    return [...list].sort((a, b) => {
      const x = value(a);
      const y = value(b);
      const c = typeof x === "number" && typeof y === "number" ? x - y : String(x).localeCompare(String(y));
      return sort.desc ? -c : c;
    });
  }, [data, search, sort]);

  const header = (key: SortKey, label: string, className = "") => (
    <TableHead className={className}>
      <button
        type="button"
        className="inline-flex items-center gap-1 hover:text-foreground"
        onClick={() => setSort((s) => ({ key, desc: s.key === key ? !s.desc : false }))}
        data-testid={`sort-${key}`}
      >
        {label}
        {sort.key !== key ? (
          <ArrowUpDown className="h-3 w-3 opacity-50" />
        ) : sort.desc ? (
          <ArrowDown className="h-3 w-3" />
        ) : (
          <ArrowUp className="h-3 w-3" />
        )}
      </button>
    </TableHead>
  );

  const [opening, setOpening] = useState<string | null>(null);
  const studio = async (d: AdminDatabase) => {
    setOpening(d.id);
    try {
      await openTabularis(adminStudioLink(d.id));
    } catch (err: any) {
      toast({ title: err?.message || t("adminDatabases.studioFailed", "The studio could not be opened."), variant: "destructive" });
    } finally {
      setOpening(null);
    }
  };

  const copy = async (name: string) => {
    setMenu(null);
    try {
      await navigator.clipboard.writeText(name);
      toast({ title: t("adminDatabases.copied", "Copied {{name}}.", { name }) });
    } catch {
      toast({ title: name });
    }
  };

  return (
    <div className="space-y-4">
      <div className="flex flex-wrap items-end justify-between gap-3">
        <div>
          <h1 className="text-2xl font-bold tracking-tight">{t("adminDatabases.title", "Databases")}</h1>
          <p className="text-sm text-muted-foreground" data-testid="db-summary">
            {data
              ? t("adminDatabases.summary", "{{n}} databases across {{users}} users, {{size}} in total.", {
                  n: data.databases,
                  users: data.accounts,
                  size: formatBytes(data.size_bytes),
                })
              : t("common.loading", "Loading…")}
          </p>
        </div>
        <Button variant="outline" size="sm" onClick={() => void load()} aria-label={t("common.refresh", "Refresh")}>
          <RefreshCw className="h-4 w-4" />
        </Button>
      </div>

      <div className="relative max-w-sm">
        <Search className="pointer-events-none absolute left-2.5 top-2.5 h-4 w-4 text-muted-foreground" />
        <Input
          value={search}
          onChange={(e) => setSearch(e.target.value)}
          placeholder={t("adminDatabases.search", "Search by database/owner…")}
          className="pl-8"
          data-testid="db-search"
        />
      </div>

      {error && <p className="rounded-md border border-destructive/30 bg-destructive/10 p-3 text-sm text-destructive">{error}</p>}

      <div className="overflow-x-auto rounded-lg border">
        <Table>
          <TableHeader>
            <TableRow>
              {header("name", t("adminDatabases.database", "Database"))}
              {header("account", t("adminDatabases.owner", "Owner"))}
              <TableHead>{t("adminDatabases.type", "Type")}</TableHead>
              {header("tables", t("adminDatabases.tables", "Tables"))}
              {header("size_bytes", t("adminDatabases.size", "Size"))}
              <TableHead className="w-[1%]" />
            </TableRow>
          </TableHeader>
          <TableBody>
            {data && rows.length === 0 && (
              <TableRow>
                <TableCell colSpan={6} className="py-10 text-center text-sm text-muted-foreground">
                  {search ? t("adminDatabases.noMatch", "No database matches.") : t("adminDatabases.none", "No databases yet.")}
                </TableCell>
              </TableRow>
            )}
            {rows.map((d) => (
              <TableRow key={d.id} data-testid={`db-row-${d.name}`}>
                <TableCell className="font-medium">
                  {d.name}
                  {d.status !== "ready" && (
                    <Badge variant="outline" className="ml-2 text-[10px]">
                      {d.status}
                    </Badge>
                  )}
                </TableCell>
                <TableCell className="text-primary">{d.account}</TableCell>
                <TableCell>
                  <span className="inline-flex items-center gap-1.5 text-sm text-muted-foreground">
                    <Database className="h-4 w-4" />
                    {ENGINE[d.engine]}
                  </span>
                </TableCell>
                <TableCell>{d.tables ?? "—"}</TableCell>
                <TableCell>{formatBytes(d.size_bytes)}</TableCell>
                <TableCell className="whitespace-nowrap text-right">
                  <div className="relative inline-flex items-center gap-1">
                    <Button
                      variant="ghost"
                      size="sm"
                      className="h-8 text-primary"
                      disabled={d.status !== "ready" || opening === d.id}
                      onClick={() => void studio(d)}
                      data-testid={`db-studio-${d.name}`}
                      title={t("adminDatabases.studioHint", "Open the account's database studio (Tabularis) in a new tab, signed in")}
                    >
                      {opening === d.id ? <RefreshCw className="mr-1.5 h-4 w-4 animate-spin" /> : <Table2 className="mr-1.5 h-4 w-4" />}
                      {t("adminDatabases.studio", "Studio")}
                    </Button>
                    <Button
                      variant="ghost"
                      size="sm"
                      className="h-8 w-8 p-0"
                      aria-label={t("adminDatabases.more", "More")}
                      aria-expanded={menu === d.id}
                      onClick={() => setMenu(menu === d.id ? null : d.id)}
                      data-testid={`db-more-${d.name}`}
                    >
                      <MoreHorizontal className="h-4 w-4" />
                    </Button>
                    {menu === d.id && (
                      <div role="menu" className="absolute right-0 top-9 z-20 w-48 rounded-md border bg-popover p-1 text-left text-sm shadow-md">
                        <button
                          type="button"
                          role="menuitem"
                          className="flex w-full items-center gap-2 rounded px-2 py-1.5 hover:bg-muted disabled:opacity-50"
                          disabled={d.status !== "ready"}
                          onClick={() => {
                            setMenu(null);
                            onOpen(d);
                          }}
                          data-testid={`db-quick-${d.name}`}
                        >
                          <Table2 className="h-3.5 w-3.5" />
                          {t("adminDatabases.quickEditor", "Quick table editor")}
                        </button>
                        <button
                          type="button"
                          role="menuitem"
                          className="flex w-full items-center gap-2 rounded px-2 py-1.5 hover:bg-muted"
                          onClick={() => void copy(d.name)}
                        >
                          <Copy className="h-3.5 w-3.5" />
                          {t("adminDatabases.copyName", "Copy name")}
                        </button>
                        <p className="px-2 py-1.5 text-xs text-muted-foreground">
                          {t("adminDatabases.onServer", "Server: {{node}}", { node: d.node })}
                        </p>
                      </div>
                    )}
                  </div>
                </TableCell>
              </TableRow>
            ))}
          </TableBody>
        </Table>
      </div>
      <p className="text-xs text-muted-foreground">
        {t("adminDatabases.measured", "Tables and sizes are as the server last measured them (about once an hour).")}
      </p>
    </div>
  );
}

function ServerTab({ server }: { server: AdminDbServer }) {
  const { t } = useTranslation();
  const [search, setSearch] = useState("");
  const q = search.trim().toLowerCase();
  const rows = server.installs.filter((m) => !q || m.name.toLowerCase().includes(q) || m.account.toLowerCase().includes(q));
  const accounts = new Set(server.installs.map((m) => m.account_id)).size;

  return (
    <div className="space-y-4">
      <div className="flex items-center gap-3">
        {server.logo_url && <img src={server.logo_url} alt="" className="h-9 w-9 rounded object-contain" />}
        <div>
          <h1 className="text-2xl font-bold tracking-tight">{server.name}</h1>
          <p className="text-sm text-muted-foreground" data-testid="server-summary">
            {t("adminDatabases.serverSummary", "{{n}} {{name}} servers across {{users}} users.", {
              n: server.installs.length,
              name: server.name,
              users: accounts,
            })}{" "}
            {server.installed
              ? t("adminDatabases.serverInstalled", "Customers whose plan includes it install it from Install an App; each runs in its own account.")
              : t("adminDatabases.serverNotInstalled", "Not installed any more: no new customer can install it; these keep running.")}
          </p>
        </div>
      </div>
      <div className="relative max-w-sm">
        <Search className="pointer-events-none absolute left-2.5 top-2.5 h-4 w-4 text-muted-foreground" />
        <Input value={search} onChange={(e) => setSearch(e.target.value)} placeholder={t("adminDatabases.serverSearch", "Search by name/owner…")} className="pl-8" />
      </div>
      <div className="overflow-x-auto rounded-lg border">
        <Table>
          <TableHeader>
            <TableRow>
              <TableHead>{t("adminDatabases.name", "Name")}</TableHead>
              <TableHead>{t("adminDatabases.owner", "Owner")}</TableHead>
              <TableHead>{t("adminDatabases.type", "Type")}</TableHead>
              <TableHead>{t("adminDatabases.memory", "Memory")}</TableHead>
              <TableHead>{t("adminDatabases.node", "Server")}</TableHead>
              <TableHead>{t("adminDatabases.status", "Status")}</TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {rows.length === 0 && (
              <TableRow>
                <TableCell colSpan={6} className="py-10 text-center text-sm text-muted-foreground">
                  {t("adminDatabases.serverNone", "No customer runs {{name}} yet.", { name: server.name })}
                </TableCell>
              </TableRow>
            )}
            {rows.map((m) => (
              <TableRow key={m.id} data-testid={`server-row-${m.account}-${m.name}`}>
                <TableCell className="font-medium">{m.name}</TableCell>
                <TableCell className="text-primary">{m.account}</TableCell>
                <TableCell>
                  <span className="inline-flex items-center gap-1.5 text-sm text-muted-foreground">
                    <Database className="h-4 w-4" />
                    {server.name} {m.version}
                  </span>
                </TableCell>
                <TableCell>{m.memory_mb} MiB</TableCell>
                <TableCell className="text-muted-foreground">{m.node}</TableCell>
                <TableCell>
                  <Badge variant={m.status === "ready" ? "secondary" : "outline"}>{m.status}</Badge>
                </TableCell>
              </TableRow>
            ))}
          </TableBody>
        </Table>
      </div>
    </div>
  );
}
