import React, { useCallback, useEffect, useMemo, useState } from "react";
import { useParams } from "@tanstack/react-router";
import { Button, Input, useToast } from "@builtpanel/ui";
import { useTranslation } from "@builtpanel/i18n";
import { FileInput, KeyRound, RefreshCw, ScanSearch, Trash2, Upload } from "lucide-react";
import { Failed, Loading, Panel, UtilityHeader } from "../server-utilities/parts";
import {
  IMPORT_SOURCES,
  READY_SOURCES,
  deleteTransfer,
  importBackupFile,
  importFromServer,
  importWithAccountLogin,
  listPlans,
  listTransfers,
  planFields,
  scanServer,
  type ImportSource,
  type PlanChoice,
  type PlanMode,
  type ScanPanel,
  type Transfer,
  type WebuzoScan,
} from "./api";

const NAMES: Record<ImportSource, string> = {
  webuzo: "Webuzo",
  cpanel: "cPanel",
  cwp: "CWP",
  directadmin: "DirectAdmin",
  vestacp: "VestaCP",
  plesk: "Plesk",
  interworx: "InterWorx",
  ispconfig: "ISPConfig",
};

const errorText = (err: unknown) => {
  const e = err as Error & { detail?: string; code?: string };
  return e.detail || e.message || String(err);
};

/** A name that can be an account here: lower-case letters and digits, starting with a letter. */
const hereName = (webuzo: string) => webuzo.toLowerCase().replace(/[^a-z0-9]/g, "").slice(0, 32);

type Tab = "import" | "enduser" | "backup" | "live" | "logs";

const TABS: Record<string, Tab[]> = {
  webuzo: ["import", "live", "logs"],
  cpanel: ["import", "enduser", "backup", "live", "logs"],
  cwp: ["import", "logs"],
  directadmin: ["import", "enduser", "backup", "logs"],
  vestacp: ["import", "logs"],
  plesk: ["import", "logs"],
  ispconfig: ["import", "logs"],
  interworx: ["import", "logs"],
};

/** The panels whose accounts can come with their own login, or from a backup file. */
type FilePanel = "cpanel" | "directadmin";

/** Import > Import from <panel>. */
export function ImportPage({ source: given }: { source?: string } = {}) {
  const { t } = useTranslation();
  const params = useParams({ strict: false }) as { source?: string };
  const source = ((given ?? params.source ?? "webuzo") as ImportSource) || "webuzo";
  const name = NAMES[source] ?? source;
  const [tab, setTab] = useState<Tab>("import");
  const ready = READY_SOURCES.includes(source);
  const tabs = TABS[source] ?? ["import", "logs"];
  useEffect(() => setTab("import"), [source]);

  const label = (k: Tab) =>
    k === "import"
      ? source === "vestacp"
        ? t("importMenu.tabServer")
        : source === "cpanel" || source === "cwp" || source === "directadmin" || source === "plesk" || source === "ispconfig" || source === "interworx"
        ? t("importMenu.tabMultiple")
        : t("importMenu.tabImport", { name })
      : t(`importMenu.tab.${k}`);

  return (
    <div className="space-y-6">
      <UtilityHeader
        icon={<FileInput className="h-5 w-5" />}
        title={t("importMenu.title", { name })}
        subtitle={t("importMenu.subtitle", { name })}
      />
      {!IMPORT_SOURCES.includes(source) || !ready ? (
        <div className="rounded-md border p-4 text-sm" role="status" data-testid="import-coming">
          {t("importMenu.coming", { name })}
        </div>
      ) : (
        <>
          <div className="flex flex-wrap gap-1 border-b" role="tablist">
            {tabs.map((k) => (
              <button
                key={k}
                role="tab"
                aria-selected={tab === k}
                onClick={() => setTab(k)}
                className={`-mb-px rounded-t-md border px-4 py-2 text-sm ${
                  tab === k ? "border-b-background bg-background font-medium" : "border-transparent text-primary"
                }`}
                data-testid={`import-tab-${k}`}
              >
                {label(k)}
              </button>
            ))}
          </div>
          {tab === "import" && <ServerForm key={source} panel={source as ScanPanel} onStarted={() => setTab("logs")} />}
          {tab === "enduser" && (
            <AccountLoginForm key={source} panel={source as FilePanel} onStarted={() => setTab("logs")} />
          )}
          {tab === "backup" && <BackupFileForm key={source} panel={source as FilePanel} onStarted={() => setTab("logs")} />}
          {tab === "live" && <LiveTransfers />}
          {tab === "logs" && <TransferLogs source={source} />}
        </>
      )}
    </div>
  );
}

function ServerForm({ panel, onStarted }: { panel: ScanPanel; onStarted: () => void }) {
  const { t } = useTranslation();
  const { toast } = useToast();
  const [host, setHost] = useState("");
  const [user, setUser] = useState("root");
  const [method, setMethod] = useState<"password" | "ssh_key">("password");
  const [key, setKey] = useState("");
  const [password, setPassword] = useState("");
  const [port, setPort] = useState("22");
  const [scan, setScan] = useState<WebuzoScan | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [chosen, setChosen] = useState<Record<string, boolean>>({});
  const [names, setNames] = useState<Record<string, string>>({});
  const [onConflict, setOnConflict] = useState<"fail" | "rename" | "skip">("fail");

  const server = () => ({
    host: host.trim(),
    ssh_port: Number(port) || 22,
    ...(panel !== "webuzo" ? { ssh_user: user.trim() || "root" } : {}),
    ...(method === "ssh_key" ? { auth_method: "ssh_key" as const, ssh_key: key } : { password }),
  });

  const run = async (hostKey?: string) => {
    if (!host.trim() || (method === "password" ? !password : !key.trim())) {
      setError(t("importMenu.needServer"));
      return;
    }
    setBusy(true);
    setError(null);
    try {
      const res = await scanServer(panel, { ...server(), host_key_sha256: hostKey });
      setScan(res);
      if (res.confirmed) {
        setChosen({});
        setNames(Object.fromEntries(res.accounts.map((a) => [a.username, hereName(a.username)])));
      }
    } catch (err) {
      setError(errorText(err));
    } finally {
      setBusy(false);
    }
  };

  // A new address or port means another server: its key must be confirmed again.
  useEffect(() => setScan(null), [host, port, user]);

  const picked = useMemo(
    () => (scan?.accounts ?? []).filter((a) => chosen[a.username] && a.domain),
    [scan, chosen],
  );

  const start = async () => {
    if (!scan || picked.length === 0) return;
    setBusy(true);
    try {
      await importFromServer(
        panel,
        { ...server(), host_key_sha256: scan.host_key },
        picked.map((a) => ({
          username: a.username,
          tenant_username: names[a.username] || hereName(a.username),
          target_domain: a.domain ?? "",
        })),
        onConflict,
      );
      toast({ title: t("common.success"), description: t("importMenu.started", { count: picked.length }) });
      setPassword("");
      setKey("");
      setScan(null);
      onStarted();
    } catch (err) {
      toast({ title: t("common.error"), description: errorText(err), variant: "destructive" });
    } finally {
      setBusy(false);
    }
  };

  const all = scan?.accounts ?? [];
  const allChosen = all.length > 0 && all.every((a) => !a.domain || chosen[a.username]);

  return (
    <div className="space-y-6">
      <Panel title={t("importMenu.server")}>
        <div className="grid gap-4 md:grid-cols-2">
          <label className="space-y-1.5 text-sm">
            <span className="font-medium">
              {panel === "cpanel"
                ? t("importMenu.cpanelHost")
                : panel === "cwp"
                  ? t("importMenu.cwpHost")
                  : panel === "directadmin"
                    ? t("importMenu.daHost")
                    : panel === "vestacp"
                      ? t("importMenu.vestaHost")
                      : panel === "plesk"
                        ? t("importMenu.pleskHost")
                        : panel === "ispconfig"
                          ? t("importMenu.ispHost")
                          : panel === "interworx"
                            ? t("importMenu.iwHost")
                            : t("importMenu.host")}
            </span>
            <Input
              value={host}
              onChange={(e) => setHost(e.target.value)}
              placeholder={panel === "vestacp" ? t("importMenu.vestaHostPlaceholder") : "203.0.113.10"}
              data-testid="webuzo-host"
            />
          </label>
          {panel !== "webuzo" && panel !== "ispconfig" && (
            <label className="space-y-1.5 text-sm">
              <span className="font-medium">
                {panel === "cpanel"
                  ? t("importMenu.whmUser")
                  : panel === "vestacp"
                    ? t("importMenu.sshUser")
                    : t("importMenu.userNameRequired")}
              </span>
              <Input value={user} onChange={(e) => setUser(e.target.value)} data-testid="cpanel-user" />
              <span className="block text-xs text-muted-foreground">{t("importMenu.whmUserHelp")}</span>
            </label>
          )}
          <div className="space-y-1.5 text-sm">
            <span className="flex items-center justify-between font-medium">
              {method === "password"
                ? panel === "ispconfig"
                  ? t("importMenu.rootPasswordRequired")
                  : t("importMenu.password")
                : t("importMenu.sshKey")}
              <select
                className="h-7 rounded-md border border-input bg-background px-2 text-xs font-normal"
                value={method}
                onChange={(e) => setMethod(e.target.value as "password" | "ssh_key")}
                data-testid="login-method"
              >
                <option value="password">{t("importMenu.withPassword")}</option>
                <option value="ssh_key">{t("importMenu.withKey")}</option>
              </select>
            </span>
            {method === "password" ? (
              <Input
                type="password"
                autoComplete="off"
                value={password}
                onChange={(e) => setPassword(e.target.value)}
                data-testid="webuzo-password"
              />
            ) : (
              <textarea
                className="h-24 w-full rounded-md border border-input bg-background px-3 py-2 font-mono text-xs"
                placeholder="-----BEGIN OPENSSH PRIVATE KEY-----"
                value={key}
                onChange={(e) => setKey(e.target.value)}
                data-testid="login-key"
              />
            )}
            <span className="block text-xs text-muted-foreground">{t("importMenu.passwordHelp")}</span>
          </div>
          {(panel === "webuzo" || panel === "cpanel") && (
          <label className="space-y-1.5 text-sm">
            <span className="font-medium">{t("importMenu.method")}</span>
            <span className="block rounded-md border px-3 py-2 text-muted-foreground">{t("importMenu.methodSsh")}</span>
          </label>
          )}
          <label className="space-y-1.5 text-sm">
            <span className="font-medium">{t("importMenu.port")}</span>
            <Input inputMode="numeric" value={port} onChange={(e) => setPort(e.target.value)} data-testid="webuzo-port" />
          </label>
          {(panel === "webuzo" || panel === "cpanel") && (
          <div className="space-y-1.5 text-sm">
            <span className="font-medium">{t("importMenu.liveTransfer")}</span>
            <label className="flex items-center gap-2 text-muted-foreground">
              <input type="checkbox" disabled /> {t("importMenu.liveTransferOption")}
            </label>
            <span className="block text-xs text-muted-foreground">{t("importMenu.liveTransferLater")}</span>
          </div>
          )}
          {panel === "cpanel" && (
            <div className="space-y-1.5 text-sm">
              <span className="font-medium">{t("importMenu.importIps")}</span>
              <label className="flex items-center gap-2 text-muted-foreground">
                <input type="checkbox" disabled /> {t("importMenu.importIpsOption")}
              </label>
              <span className="block text-xs text-muted-foreground">{t("importMenu.importIpsLater")}</span>
            </div>
          )}
        </div>
        <div className="mt-5 flex justify-center">
          <Button onClick={() => void run()} disabled={busy} data-testid="webuzo-scan">
            <ScanSearch className="mr-1.5 h-4 w-4" />
            {panel === "cpanel"
              ? t("importMenu.scanCpanel")
              : panel === "cwp"
                ? t("importMenu.fetchAccounts")
                : panel === "directadmin"
                  ? t("importMenu.scanDa")
                  : panel === "vestacp"
                    ? t("importMenu.scanUsers")
                    : panel === "plesk"
                      ? t("importMenu.scanPlesk")
                      : panel === "ispconfig"
                        ? t("importMenu.scanIsp")
                        : panel === "interworx"
                          ? t("importMenu.scanIw")
                          : t("importMenu.scan")}
          </Button>
        </div>
        <p className="mt-4 text-center text-sm text-muted-foreground">
          {panel === "cpanel"
            ? t("importMenu.noteCpanel")
            : panel === "cwp"
              ? t("importMenu.noteCwp")
              : panel === "directadmin"
                ? t("importMenu.noteDa")
                : panel === "vestacp"
                  ? t("importMenu.noteVesta")
                  : panel === "plesk"
                    ? t("importMenu.notePlesk")
                    : panel === "ispconfig"
                      ? t("importMenu.noteIsp")
                      : panel === "interworx"
                        ? t("importMenu.noteIw")
                        : t("importMenu.note")}
        </p>
      </Panel>

      {error && <Failed message={error} />}

      {scan && !scan.confirmed && (
        <Panel title={t("importMenu.hostKey")} testId="webuzo-hostkey">
          <p className="text-sm">{t("importMenu.hostKeyHelp")}</p>
          <code className="mt-3 block break-all rounded-md bg-muted px-3 py-2 text-sm">{scan.host_key}</code>
          <div className="mt-4 flex justify-center">
            <Button onClick={() => void run(scan.host_key)} disabled={busy} data-testid="webuzo-trust">
              <KeyRound className="mr-1.5 h-4 w-4" />
              {t("importMenu.trust")}
            </Button>
          </div>
        </Panel>
      )}

      {scan?.confirmed && (
        <Panel title={t("importMenu.accounts", { count: all.length })} testId="webuzo-accounts">
          {all.length === 0 ? (
            <p className="text-sm text-muted-foreground">{t("importMenu.noAccounts", { name: NAMES[panel] })}</p>
          ) : (
            <>
              <div className="overflow-x-auto">
                <table className="w-full text-sm">
                  <thead>
                    <tr className="border-b text-left text-muted-foreground">
                      <th className="p-2">
                        <input
                          type="checkbox"
                          aria-label={t("importMenu.all")}
                          checked={allChosen}
                          onChange={(e) =>
                            setChosen(Object.fromEntries(all.filter((a) => a.domain).map((a) => [a.username, e.target.checked])))
                          }
                        />
                      </th>
                      <th className="p-2">{t("importMenu.user")}</th>
                      <th className="p-2">{t("importMenu.domain")}</th>
                      <th className="p-2">{t("importMenu.plan")}</th>
                      <th className="p-2">{t("importMenu.owner")}</th>
                      <th className="p-2">{t("importMenu.nameHere")}</th>
                    </tr>
                  </thead>
                  <tbody>
                    {all.map((a) => (
                      <tr key={a.username} className="border-b last:border-0">
                        <td className="p-2">
                          <input
                            type="checkbox"
                            aria-label={a.username}
                            disabled={!a.domain}
                            checked={!!chosen[a.username]}
                            onChange={(e) => setChosen((c) => ({ ...c, [a.username]: e.target.checked }))}
                            data-testid={`webuzo-pick-${a.username}`}
                          />
                        </td>
                        <td className="p-2 font-medium">
                          {a.username}
                          {a.exists_here && (
                            <span className="ml-2 rounded bg-amber-500/15 px-1.5 py-0.5 text-xs text-amber-700 dark:text-amber-400">
                              {t("importMenu.existsHere")}
                            </span>
                          )}
                        </td>
                        <td className="p-2">
                          {a.domain ?? "—"}
                          {a.domains > 1 && <span className="ml-1 text-xs text-muted-foreground">+{a.domains - 1}</span>}
                        </td>
                        <td className="p-2">{a.plan ?? "—"}</td>
                        <td className="p-2">{a.owner ?? "—"}</td>
                        <td className="p-2">
                          <Input
                            className="h-8 w-40"
                            value={names[a.username] ?? ""}
                            onChange={(e) => setNames((n) => ({ ...n, [a.username]: e.target.value.toLowerCase() }))}
                          />
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
              <div className="mt-4 flex flex-wrap items-center justify-center gap-3">
                <label className="flex items-center gap-2 text-sm">
                  <span className="text-muted-foreground">{t("importMenu.onConflict")}</span>
                  <select
                    className="h-9 rounded-md border border-input bg-background px-3 text-sm"
                    value={onConflict}
                    onChange={(e) => setOnConflict(e.target.value as "fail" | "rename" | "skip")}
                  >
                    <option value="fail">{t("importMenu.conflict.fail")}</option>
                    <option value="rename">{t("importMenu.conflict.rename")}</option>
                    <option value="skip">{t("importMenu.conflict.skip")}</option>
                  </select>
                </label>
                <Button onClick={() => void start()} disabled={busy || picked.length === 0} data-testid="webuzo-import">
                  {t("importMenu.importChosen", { count: picked.length })}
                </Button>
              </div>
              <p className="mt-3 text-center text-xs text-muted-foreground">
                {panel === "webuzo" ? t("importMenu.whatComes") : t("importMenu.whatComesCpanel")}
              </p>
            </>
          )}
        </Panel>
      )}
    </div>
  );
}

/** "Create user with": the backup's plan, a plan here, or the default plan. */
function PlanPicker({
  mode,
  onMode,
  planId,
  onPlan,
}: {
  mode: PlanMode;
  onMode: (m: PlanMode) => void;
  planId: string;
  onPlan: (id: string) => void;
}) {
  const { t } = useTranslation();
  const [plans, setPlans] = useState<PlanChoice[]>([]);
  useEffect(() => {
    listPlans()
      .then(setPlans)
      .catch(() => setPlans([]));
  }, []);
  return (
    <fieldset className="space-y-2 text-sm">
      <legend className="mb-1 font-medium">{t("importMenu.createWith")}</legend>
      {(["backup", "existing", "default"] as PlanMode[]).map((m) => (
        <label key={m} className="flex items-center gap-2">
          <input type="radio" name="plan-mode" checked={mode === m} onChange={() => onMode(m)} data-testid={`plan-${m}`} />
          {t(`importMenu.planMode.${m}`)}
        </label>
      ))}
      {mode === "existing" && (
        <select
          className="h-9 w-full rounded-md border border-input bg-background px-3 text-sm"
          value={planId}
          onChange={(e) => onPlan(e.target.value)}
          data-testid="plan-select"
        >
          <option value="">{t("importMenu.choosePlan")}</option>
          {plans.map((p) => (
            <option key={p.id} value={p.id}>
              {p.name}
            </option>
          ))}
        </select>
      )}
    </fieldset>
  );
}

/** Import from cPanel or DirectAdmin > Import with enduser credentials. */
function AccountLoginForm({ panel, onStarted }: { panel: FilePanel; onStarted: () => void }) {
  const { t } = useTranslation();
  const { toast } = useToast();
  const [host, setHost] = useState("");
  const [user, setUser] = useState("");
  const [password, setPassword] = useState("");
  const [selfSigned, setSelfSigned] = useState(false);
  const [existing, setExisting] = useState(false);
  const [mode, setMode] = useState<PlanMode>("backup");
  const [planId, setPlanId] = useState("");
  const [busy, setBusy] = useState(false);
  const da = panel === "directadmin";

  const start = async () => {
    if (!host.trim() || !user.trim() || !password) {
      toast({ title: t("common.error"), description: t("importMenu.needAccount"), variant: "destructive" });
      return;
    }
    setBusy(true);
    try {
      await importWithAccountLogin(panel, {
        ...(da ? { use_existing_backup: existing } : {}),
        host: host.trim(),
        username: user.trim().toLowerCase(),
        password,
        insecure_tls: selfSigned,
        on_conflict: "fail",
        ...planFields(mode, planId),
      });
      toast({ title: t("common.success"), description: t("importMenu.started", { count: 1 }) });
      setPassword("");
      onStarted();
    } catch (err) {
      toast({ title: t("common.error"), description: errorText(err), variant: "destructive" });
    } finally {
      setBusy(false);
    }
  };

  return (
    <Panel title={t("importMenu.tab.enduser")} testId={`${panel}-enduser`}>
      <div className="grid gap-4 md:grid-cols-2">
        <label className="space-y-1.5 text-sm">
          <span className="font-medium">{da ? t("importMenu.daHostRequired") : t("importMenu.cpanelHostRequired")}</span>
          <Input value={host} onChange={(e) => setHost(e.target.value)} placeholder="server.example.com" data-testid="enduser-host" />
        </label>
        <label className="space-y-1.5 text-sm">
          <span className="font-medium">{t("importMenu.userNameRequired")}</span>
          <Input value={user} onChange={(e) => setUser(e.target.value)} data-testid="enduser-user" />
        </label>
        <label className="space-y-1.5 text-sm">
          <span className="font-medium">{t("importMenu.accountPassword")}</span>
          <Input
            type="password"
            autoComplete="off"
            value={password}
            onChange={(e) => setPassword(e.target.value)}
            data-testid="enduser-password"
          />
          <span className="block text-xs text-muted-foreground">{t("importMenu.passwordHelp")}</span>
        </label>
        <PlanPicker mode={mode} onMode={setMode} planId={planId} onPlan={setPlanId} />
        {da && (
          <label className="flex items-start gap-2 text-sm md:col-span-2">
            <input
              type="checkbox"
              checked={existing}
              onChange={(e) => setExisting(e.target.checked)}
              className="mt-0.5"
              data-testid="enduser-existing"
            />
            <span>{t("importMenu.scanExisting")}</span>
          </label>
        )}
        <label className="flex items-start gap-2 text-sm md:col-span-2">
          <input type="checkbox" checked={selfSigned} onChange={(e) => setSelfSigned(e.target.checked)} className="mt-0.5" />
          <span>
            {t("importMenu.selfSigned")}
            <span className="block text-xs text-muted-foreground">{t("importMenu.selfSignedHelp")}</span>
          </span>
        </label>
      </div>
      <div className="mt-5 flex justify-center">
        <Button onClick={() => void start()} disabled={busy} data-testid="enduser-start">
          {t("importMenu.startImport")}
        </Button>
      </div>
      <p className="mt-4 text-center text-sm text-muted-foreground">
        {da ? t("importMenu.enduserNoteDa") : t("importMenu.enduserNote")}
      </p>
    </Panel>
  );
}

/**
 * Import from cPanel or DirectAdmin > Import from backup: a backup in the panel's import folder.
 * A DirectAdmin backup names its account and domain, so both may be left empty.
 */
function BackupFileForm({ panel, onStarted }: { panel: FilePanel; onStarted: () => void }) {
  const { t } = useTranslation();
  const { toast } = useToast();
  const [file, setFile] = useState("");
  const [user, setUser] = useState("");
  const [domain, setDomain] = useState("");
  const [mode, setMode] = useState<PlanMode>("backup");
  const [planId, setPlanId] = useState("");
  const [busy, setBusy] = useState(false);
  const da = panel === "directadmin";

  const start = async () => {
    if (!file.trim() || (!da && (!user.trim() || !domain.trim()))) {
      toast({ title: t("common.error"), description: t("importMenu.needBackup"), variant: "destructive" });
      return;
    }
    setBusy(true);
    try {
      await importBackupFile(panel, {
        backup_file: file.trim(),
        tenant_username: user.trim().toLowerCase(),
        target_domain: domain.trim().toLowerCase(),
        on_conflict: "fail",
        ...planFields(mode, planId),
      });
      toast({ title: t("common.success"), description: t("importMenu.started", { count: 1 }) });
      onStarted();
    } catch (err) {
      toast({ title: t("common.error"), description: errorText(err), variant: "destructive" });
    } finally {
      setBusy(false);
    }
  };

  return (
    <Panel title={t("importMenu.tab.backup")} testId={`${panel}-backup`}>
      <div className="grid gap-4 md:grid-cols-2">
        <div className="space-y-4">
          <label className="block space-y-1.5 text-sm">
            <span className="font-medium">{da ? t("importMenu.backupFileDa") : t("importMenu.backupFile")}</span>
            <Input
              value={file}
              onChange={(e) => setFile(e.target.value)}
              placeholder={da ? "user.admin.alice.tar.zst" : "cpmove-alice.tar.gz"}
              data-testid="backup-file"
            />
            <span className="block text-xs text-muted-foreground">
              {da ? t("importMenu.backupFileHelpDa") : t("importMenu.backupFileHelp")}
            </span>
          </label>
          <label className="block space-y-1.5 text-sm">
            <span className="font-medium">{t("importMenu.nameHere")}</span>
            <Input
              value={user}
              onChange={(e) => setUser(e.target.value)}
              placeholder={da ? t("importMenu.fromBackup") : undefined}
              data-testid="backup-user"
            />
          </label>
          <label className="block space-y-1.5 text-sm">
            <span className="font-medium">{t("importMenu.domain")}</span>
            <Input
              value={domain}
              onChange={(e) => setDomain(e.target.value)}
              placeholder={da ? t("importMenu.fromBackup") : "example.com"}
              data-testid="backup-domain"
            />
          </label>
        </div>
        <PlanPicker mode={mode} onMode={setMode} planId={planId} onPlan={setPlanId} />
      </div>
      <div className="mt-5 flex justify-center">
        <Button onClick={() => void start()} disabled={busy} data-testid="backup-start">
          <Upload className="mr-1.5 h-4 w-4" />
          {t("importMenu.startImport")}
        </Button>
      </div>
    </Panel>
  );
}

/** Disable Live Transfer: there are none, as live transfer is not offered yet. */
function LiveTransfers() {
  const { t } = useTranslation();
  return (
    <Panel title={t("importMenu.tab.live")} testId="import-live">
      <p className="text-sm text-muted-foreground">{t("importMenu.liveHelp")}</p>
      <div className="mt-4 rounded-md border bg-muted/40 p-3 text-sm">{t("importMenu.noLive")}</div>
    </Panel>
  );
}

function statusTone(status: Transfer["status"]) {
  switch (status) {
    case "completed":
      return "text-emerald-600";
    case "failed":
      return "text-destructive";
    case "cancelled":
      return "text-muted-foreground";
    default:
      return "text-primary";
  }
}

/** The transfers from one panel, with the log of the one picked. */
function TransferLogs({ source }: { source: string }) {
  const { t } = useTranslation();
  const { toast } = useToast();
  const [items, setItems] = useState<Transfer[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [picked, setPicked] = useState<string | null>(null);

  const load = useCallback(async () => {
    try {
      const list = await listTransfers(source);
      setItems(list);
      setError(null);
      setPicked((p) => p ?? list[0]?.id ?? null);
    } catch (err) {
      setError(errorText(err));
    }
  }, [source]);

  useEffect(() => {
    void load();
  }, [load]);

  const running = (items ?? []).some((x) => x.status === "running" || x.status === "pending");
  useEffect(() => {
    if (!running) return;
    const id = setInterval(() => void load(), 3000);
    return () => clearInterval(id);
  }, [running, load]);

  const clear = async () => {
    const done = (items ?? []).filter((x) => x.status !== "running" && x.status !== "pending");
    try {
      await Promise.all(done.map((x) => deleteTransfer(x.id)));
      setPicked(null);
      await load();
    } catch (err) {
      toast({ title: t("common.error"), description: errorText(err), variant: "destructive" });
    }
  };

  if (error) return <Failed message={error} onRetry={() => void load()} />;
  if (!items) return <Loading />;
  const current = items.find((x) => x.id === picked) ?? null;

  return (
    <Panel title={t("importMenu.tab.logs")} testId="import-logs">
      {items.length === 0 ? (
        <p className="text-sm text-muted-foreground">{t("importMenu.noTransfers")}</p>
      ) : (
        <div className="grid gap-4 lg:grid-cols-[18rem_1fr]">
          <ul className="space-y-1 text-sm">
            {items.map((x) => (
              <li key={x.id}>
                <button
                  className={`w-full rounded-md border px-3 py-2 text-left ${x.id === picked ? "border-primary bg-primary/5" : ""}`}
                  onClick={() => setPicked(x.id)}
                >
                  <span className="font-medium">{x.tenant_username}</span>{" "}
                  <span className="text-muted-foreground">{x.target_domain}</span>
                  <span className={`block text-xs ${statusTone(x.status)}`}>
                    {t(`importMenu.status.${x.status}`)} · {x.progress_percent}% {x.current_step && `· ${x.current_step}`}
                  </span>
                </button>
              </li>
            ))}
          </ul>
          <div className="min-w-0">
            {current?.error_message && (
              <div className="mb-2 rounded-md border border-destructive/40 bg-destructive/5 p-2 text-sm text-destructive">
                {current.error_message}
              </div>
            )}
            <pre
              className="h-96 overflow-auto whitespace-pre-wrap break-words rounded-md border bg-muted/40 p-3 font-mono text-xs"
              data-testid="import-log-text"
            >
              {current ? current.logs.join("\n") : ""}
            </pre>
          </div>
        </div>
      )}
      <div className="mt-4 flex justify-center gap-2">
        <Button onClick={() => void load()} data-testid="import-refresh">
          <RefreshCw className="mr-1.5 h-4 w-4" />
          {t("importMenu.refresh")}
        </Button>
        <Button variant="outline" onClick={() => void clear()} disabled={items.length === 0}>
          <Trash2 className="mr-1.5 h-4 w-4" />
          {t("importMenu.clear")}
        </Button>
      </div>
    </Panel>
  );
}
