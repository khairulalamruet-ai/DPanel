import React, { useCallback, useEffect, useState } from "react";
import {
  Badge,
  Button,
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
  Input,
  useToast,
} from "@builtpanel/ui";
import { useTranslation } from "@builtpanel/i18n";
import { apiFetch } from "@builtpanel/api";
import { Code2, Plus, RefreshCw, RotateCw, Trash2, Pencil } from "lucide-react";

export type RuntimeKind = "node" | "python" | "rust" | "go" | "java" | "ruby" | "perl" | "dotnet" | "erlang";

/** `RuntimeAppView`. */
export interface RuntimeApp {
  id: string;
  name: string;
  kind: RuntimeKind | "container";
  version: string;
  dir: string;
  start_command: string;
  install: boolean;
  port: number;
  memory_mb: number;
  env_names: string[];
  status: "pending" | "ready" | "failed" | "removing";
  error?: string | null;
  domain?: string | null;
}

/** `GET /api/v1/client/runtime-apps/runtimes`. */
export type Runtimes = Record<RuntimeKind, string[]>;

const BASE = "/api/v1/client/runtime-apps";
const KINDS: { key: RuntimeKind; label: string; start: string; hint: string }[] = [
  { key: "node", label: "Node.js", start: "node server.js", hint: "npm ci (or npm install) runs first when package.json is there." },
  { key: "python", label: "Python", start: "python -m gunicorn app:app -b 0.0.0.0:$PORT", hint: "pip installs requirements.txt first." },
  { key: "rust", label: "Rust", start: "./target/release/myapp", hint: "cargo build --release runs first; start the program it builds (the name in Cargo.toml)." },
  { key: "go", label: "Go", start: "./bin/myapp", hint: "go build runs first when go.mod is there; every main package ends up in bin/." },
  { key: "java", label: "Java", start: "java -jar target/myapp.jar", hint: "Maven (pom.xml) or your Gradle wrapper (gradlew) builds first; start the jar it makes." },
  { key: "ruby", label: "Ruby", start: "bundle exec puma -b tcp://0.0.0.0:$PORT", hint: "bundle install runs first when a Gemfile is there (without the development and test groups)." },
  { key: "perl", label: "Perl", start: "plackup -p $PORT app.psgi", hint: "cpanm installs the modules of cpanfile into local/ first." },
  { key: "dotnet", label: ".NET", start: "dotnet out/MyApp.dll", hint: "dotnet publish runs first and puts the program in out/; it listens on PORT by itself." },
  { key: "erlang", label: "Erlang", start: "_build/prod/rel/myapp/bin/myapp foreground", hint: "rebar3 as prod release runs first when rebar.config is there." },
];

const NO_RUNTIMES: Runtimes = { node: [], python: [], rust: [], go: [], java: [], ruby: [], perl: [], dotnet: [], erlang: [] };

interface Form {
  name: string;
  kind: RuntimeKind;
  version: string;
  dir: string;
  start_command: string;
  port: string;
  memory_mb: string;
  install: boolean;
  env: string;
}

const empty = (kind: RuntimeKind = "node"): Form => ({
  name: "",
  kind,
  version: "",
  dir: "",
  start_command: KINDS.find((k) => k.key === kind)!.start,
  port: "3000",
  memory_mb: "256",
  install: true,
  env: "",
});

/** `NAME=value` lines to an object; a line without `=` is an error. */
export function parseEnv(text: string): { env: Record<string, string>; error?: string } {
  const env: Record<string, string> = {};
  for (const raw of text.split("\n")) {
    const line = raw.trim();
    if (!line || line.startsWith("#")) continue;
    const at = line.indexOf("=");
    if (at < 1) return { env, error: `"${line}" is not NAME=value` };
    env[line.slice(0, at).trim()] = line.slice(at + 1);
  }
  return { env };
}

const statusColour: Record<string, string> = {
  ready: "bg-emerald-500/15 text-emerald-700 dark:text-emerald-400",
  pending: "bg-amber-500/15 text-amber-700 dark:text-amber-400",
  failed: "bg-red-500/15 text-red-700 dark:text-red-400",
  removing: "bg-muted text-muted-foreground",
};

/** The account's own applications (Node.js, Python, Rust, Go, Java, Ruby, Perl, .NET, Erlang). */
export function ApplicationsPage() {
  const { t } = useTranslation();
  const { toast } = useToast();
  const [apps, setApps] = useState<RuntimeApp[] | null>(null);
  const [limit, setLimit] = useState<number | null>(null);
  const [runtimes, setRuntimes] = useState<Runtimes>(NO_RUNTIMES);
  const [error, setError] = useState<string | null>(null);
  const [editing, setEditing] = useState<RuntimeApp | "new" | null>(null);
  const [form, setForm] = useState<Form>(empty());
  const [busy, setBusy] = useState(false);

  const load = useCallback(async () => {
    try {
      const res = await apiFetch<{ items: RuntimeApp[]; limit?: number | null }>(BASE);
      setApps(res.items.filter((a) => a.kind !== "container"));
      setLimit(res.limit ?? null);
      setError(null);
    } catch (err: any) {
      setError(err?.details?.detail || err?.message || t("applications.loadError", "The applications could not be loaded."));
    }
  }, [t]);

  useEffect(() => {
    void load();
    apiFetch<Runtimes>(`${BASE}/runtimes`)
      .then((r) => setRuntimes({ ...NO_RUNTIMES, ...r }))
      .catch(() => undefined);
  }, [load]);

  const openNew = () => {
    setForm(empty());
    setEditing("new");
  };

  const openEdit = (a: RuntimeApp) => {
    setForm({
      name: a.name,
      kind: a.kind as RuntimeKind,
      version: a.version,
      dir: a.dir,
      start_command: a.start_command,
      port: String(a.port),
      memory_mb: String(a.memory_mb),
      install: a.install,
      env: "",
    });
    setEditing(a);
  };

  const submit = async () => {
    const { env, error: envError } = parseEnv(form.env);
    if (envError) {
      toast({ title: envError, variant: "destructive" });
      return;
    }
    const isNew = editing === "new";
    const body: Record<string, unknown> = {
      start_command: form.start_command.trim(),
      dir: form.dir.trim(),
      port: Number(form.port) || 3000,
      memory_mb: Number(form.memory_mb) || 256,
      install: form.install,
      version: form.version || null,
    };
    if (isNew) {
      body.name = form.name.trim();
      body.kind = form.kind;
    }
    // Left empty when editing, the environment stays as it is.
    if (isNew || form.env.trim()) body.env = env;
    setBusy(true);
    try {
      await apiFetch(isNew ? BASE : `${BASE}/${encodeURIComponent((editing as RuntimeApp).id)}`, {
        method: isNew ? "POST" : "PUT",
        body: JSON.stringify(body),
      });
      toast({ title: t("applications.saved", "{{name}} is being set up; it starts in a minute.", { name: form.name }) });
      setEditing(null);
      await load();
    } catch (err: any) {
      toast({ title: err?.details?.detail || err?.message || t("applications.failed", "That did not work."), variant: "destructive" });
    } finally {
      setBusy(false);
    }
  };

  const act = async (a: RuntimeApp, what: "redeploy" | "delete") => {
    if (what === "delete" && !window.confirm(t("applications.confirmDelete", "Remove {{name}}? Its files stay.", { name: a.name }))) return;
    try {
      await apiFetch(
        what === "redeploy" ? `${BASE}/${encodeURIComponent(a.id)}/redeploy` : `${BASE}/${encodeURIComponent(a.id)}`,
        what === "redeploy" ? { method: "POST", body: JSON.stringify({ install: true }) } : { method: "DELETE" },
      );
      await load();
    } catch (err: any) {
      toast({ title: err?.details?.detail || err?.message || t("applications.failed", "That did not work."), variant: "destructive" });
    }
  };

  const kind = KINDS.find((k) => k.key === form.kind)!;
  const versions = runtimes[form.kind] ?? [];
  const set = (patch: Partial<Form>) => setForm((f) => ({ ...f, ...patch }));

  return (
    <div className="space-y-6" data-testid="applications-page">
      <div className="flex flex-wrap items-start justify-between gap-3 border-b pb-4">
        <div>
          <h1 className="text-2xl font-bold tracking-tight">{t("applications.title", "Applications")}</h1>
          <p className="text-sm text-muted-foreground">
            {t(
              "applications.subtitle",
              "Run your own Node.js, Python, Rust, Go, Java, Ruby, Perl, .NET or Erlang application from your files. It gets the port in PORT and can be shown on one of your domains.",
            )}
            {limit !== null && ` ${t("applications.limit", "Your plan allows {{n}}.", { n: limit })}`}
          </p>
        </div>
        <div className="flex gap-2">
          <Button variant="outline" size="sm" onClick={() => void load()}>
            <RefreshCw className="mr-1.5 h-3.5 w-3.5" />
            {t("common.refresh", "Refresh")}
          </Button>
          <Button size="sm" onClick={openNew} data-testid="app-new">
            <Plus className="mr-1.5 h-3.5 w-3.5" />
            {t("applications.new", "New application")}
          </Button>
        </div>
      </div>

      {!apps ? (
        <p className="text-sm text-muted-foreground">{error ?? t("common.loading", "Loading...")}</p>
      ) : apps.length === 0 ? (
        <div className="rounded-xl border bg-card p-10 text-center">
          <Code2 className="mx-auto mb-3 h-8 w-8 text-muted-foreground" />
          <p className="text-sm text-muted-foreground">{t("applications.none", "No application yet.")}</p>
        </div>
      ) : (
        <div className="overflow-x-auto rounded-lg border bg-card">
          <table className="w-full text-sm">
            <thead className="border-b bg-muted/40 text-left text-xs uppercase text-muted-foreground">
              <tr>
                <th className="px-4 py-2.5">{t("applications.name", "Name")}</th>
                <th className="px-4 py-2.5">{t("applications.runtime", "Runtime")}</th>
                <th className="px-4 py-2.5">{t("applications.start", "Start command")}</th>
                <th className="px-4 py-2.5">{t("applications.port", "Port")}</th>
                <th className="px-4 py-2.5">{t("applications.status", "Status")}</th>
                <th className="px-4 py-2.5 text-right">{t("common.actions", "Actions")}</th>
              </tr>
            </thead>
            <tbody>
              {apps.map((a) => (
                <tr key={a.id} className="border-b last:border-0 align-top" data-testid={`runtime-app-${a.name}`}>
                  <td className="px-4 py-2.5">
                    <div className="font-medium">{a.name}</div>
                    <div className="text-xs text-muted-foreground">{a.domain ?? (a.dir || "/")}</div>
                  </td>
                  <td className="px-4 py-2.5">
                    {KINDS.find((k) => k.key === a.kind)?.label ?? a.kind} {a.version}
                  </td>
                  <td className="px-4 py-2.5 font-mono text-xs">{a.start_command}</td>
                  <td className="px-4 py-2.5">{a.port}</td>
                  <td className="px-4 py-2.5">
                    <Badge className={statusColour[a.status] ?? ""} variant="outline">
                      {a.status}
                    </Badge>
                    {a.error && <p className="mt-1 max-w-xs text-xs text-red-600">{a.error}</p>}
                  </td>
                  <td className="px-4 py-2.5 text-right whitespace-nowrap">
                    <Button size="sm" variant="ghost" onClick={() => openEdit(a)} aria-label={t("common.edit", "Edit")}>
                      <Pencil className="h-3.5 w-3.5" />
                    </Button>
                    <Button size="sm" variant="ghost" onClick={() => void act(a, "redeploy")} aria-label={t("applications.redeploy", "Redeploy")}>
                      <RotateCw className="h-3.5 w-3.5" />
                    </Button>
                    <Button size="sm" variant="ghost" onClick={() => void act(a, "delete")} aria-label={t("common.delete", "Delete")}>
                      <Trash2 className="h-3.5 w-3.5" />
                    </Button>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}

      <Dialog open={editing !== null} onOpenChange={(o) => !o && setEditing(null)}>
        <DialogContent onClose={() => setEditing(null)} className="max-w-xl">
          <DialogHeader>
            <DialogTitle>
              {editing === "new" ? t("applications.new", "New application") : t("applications.edit", "Edit {{name}}", { name: form.name })}
            </DialogTitle>
            <DialogDescription>{t(`applications.hint.${form.kind}`, kind.hint)}</DialogDescription>
          </DialogHeader>
          <div className="grid gap-3 sm:grid-cols-2">
            {editing === "new" && (
              <>
                <label className="space-y-1 text-sm">
                  <span className="font-medium">{t("applications.name", "Name")}</span>
                  <Input value={form.name} onChange={(e) => set({ name: e.target.value })} placeholder="api" data-testid="app-name" />
                </label>
                <label className="space-y-1 text-sm">
                  <span className="font-medium">{t("applications.runtime", "Runtime")}</span>
                  <select
                    value={form.kind}
                    onChange={(e) => {
                      const k = e.target.value as RuntimeKind;
                      set({ kind: k, version: "", start_command: KINDS.find((x) => x.key === k)!.start });
                    }}
                    className="h-9 w-full rounded-md border bg-background px-2 text-sm"
                    data-testid="app-kind"
                  >
                    {KINDS.map((k) => (
                      <option key={k.key} value={k.key}>
                        {k.label}
                      </option>
                    ))}
                  </select>
                </label>
              </>
            )}
            <label className="space-y-1 text-sm">
              <span className="font-medium">{t("applications.version", "Version")}</span>
              <select
                value={form.version}
                onChange={(e) => set({ version: e.target.value })}
                className="h-9 w-full rounded-md border bg-background px-2 text-sm"
                data-testid="app-version"
              >
                <option value="">{t("applications.newest", "Newest")}</option>
                {versions.map((v) => (
                  <option key={v} value={v}>
                    {kind.label} {v}
                  </option>
                ))}
              </select>
            </label>
            <label className="space-y-1 text-sm">
              <span className="font-medium">{t("applications.dir", "Folder (below your web folder)")}</span>
              <Input value={form.dir} onChange={(e) => set({ dir: e.target.value })} placeholder="myapp" />
            </label>
            <label className="space-y-1 text-sm sm:col-span-2">
              <span className="font-medium">{t("applications.start", "Start command")}</span>
              <Input
                value={form.start_command}
                onChange={(e) => set({ start_command: e.target.value })}
                className="font-mono"
                data-testid="app-start"
              />
            </label>
            <label className="space-y-1 text-sm">
              <span className="font-medium">{t("applications.port", "Port")}</span>
              <Input type="number" value={form.port} onChange={(e) => set({ port: e.target.value })} />
            </label>
            <label className="space-y-1 text-sm">
              <span className="font-medium">{t("applications.memory", "Memory (MiB)")}</span>
              <Input type="number" value={form.memory_mb} onChange={(e) => set({ memory_mb: e.target.value })} />
            </label>
            <label className="space-y-1 text-sm sm:col-span-2">
              <span className="font-medium">{t("applications.env", "Environment (NAME=value, one a line)")}</span>
              <textarea
                value={form.env}
                onChange={(e) => set({ env: e.target.value })}
                rows={3}
                className="w-full rounded-md border bg-background p-2 font-mono text-xs"
                placeholder={editing !== "new" ? t("applications.envKeep", "Empty: keep the environment as it is") : "DATABASE_URL=..."}
              />
            </label>
            <label className="flex items-center gap-2 text-sm sm:col-span-2">
              <input type="checkbox" checked={form.install} onChange={(e) => set({ install: e.target.checked })} />
              {t("applications.install", "Install the dependencies (or build) before it starts")}
            </label>
          </div>
          <DialogFooter>
            <Button variant="outline" onClick={() => setEditing(null)}>
              {t("common.cancel", "Cancel")}
            </Button>
            <Button onClick={() => void submit()} disabled={busy || !form.start_command.trim() || (editing === "new" && !form.name.trim())} data-testid="app-save">
              {t("common.save", "Save")}
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </div>
  );
}
