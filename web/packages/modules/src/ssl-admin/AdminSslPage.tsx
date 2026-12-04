import React, { useCallback, useEffect, useState } from "react";
import {
  Badge,
  Button,
  Card,
  CardContent,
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
import { Ban, KeyRound, Lock, RefreshCw, ScrollText, Server, Settings2, ShieldCheck } from "lucide-react";
import { Failed, Loading, NoNodes, NodePicker, UtilityHeader, useNodes } from "../server-utilities/parts";
import { SudoConfirmModal } from "../server-tools/SudoConfirmModal";
import {
  KEY_TYPES,
  REVOKE_REASONS,
  chooseServiceCertificate,
  confirmPassword,
  installMissing,
  listCertificates,
  listServiceCertificates,
  needsReauth,
  readKeyType,
  readSslLog,
  renewCertificates,
  resetServiceCertificate,
  revokeCertificate,
  saveKeyType,
  setAutoSsl,
  type CertificateEntry,
  type RenewQueued,
  type RevokeReason,
  type ServiceCertificateList,
  type ServiceCertificateView,
  type ServiceChoice,
  type SslLog,
} from "./api";

type Tab = "certificates" | "services" | "log" | "settings";
const PAGE = 50;

const errorText = (err: unknown) => (err as Error)?.message || String(err);

const day = (iso?: string | null) => (iso ? new Date(iso).toLocaleDateString() : "—");
const dayOfSeconds = (s?: number | null) => (s ? new Date(s * 1000).toLocaleDateString() : "—");

/** Runs a change that may need the password confirmed first; asks for it, then runs it again. */
function useSudo() {
  const [pending, setPending] = useState<(() => Promise<void>) | null>(null);
  const run = useCallback(async (action: () => Promise<void>) => {
    try {
      await action();
    } catch (err) {
      if (needsReauth(err)) {
        setPending(() => action);
        return;
      }
      throw err;
    }
  }, []);
  return { pending, setPending, run };
}

function StateBadge({ state }: { state: string }) {
  const { t } = useTranslation();
  const tone: Record<string, "default" | "secondary" | "destructive" | "outline" | "success"> = {
    valid: "success",
    applied: "success",
    expiring: "secondary",
    pending: "secondary",
    expired: "destructive",
    failed: "destructive",
  };
  return (
    <Badge variant={tone[state] ?? "outline"} data-testid={`ssl-state-${state}`}>
      {t(`sslAdmin.state.${state}`)}
    </Badge>
  );
}

// ------------------------------------------------------------------------------ certificates

function CertificatesTab({ sudo }: { sudo: ReturnType<typeof useSudo> }) {
  const { t } = useTranslation();
  const { toast } = useToast();
  const [q, setQ] = useState("");
  const [state, setState] = useState("");
  const [kind, setKind] = useState("");
  const [offset, setOffset] = useState(0);
  const [items, setItems] = useState<CertificateEntry[]>([]);
  const [total, setTotal] = useState(0);
  const [selected, setSelected] = useState<Set<string>>(new Set());
  const [loading, setLoading] = useState(true);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [revoking, setRevoking] = useState<CertificateEntry | null>(null);
  const [reason, setReason] = useState<RevokeReason>("key_compromise");

  const load = useCallback(async () => {
    setLoading(true);
    setError(null);
    try {
      const list = await listCertificates({ q, state, kind, offset, limit: PAGE });
      setItems(list.items);
      setTotal(list.total);
    } catch (err) {
      setError(errorText(err));
    } finally {
      setLoading(false);
    }
  }, [q, state, kind, offset]);

  useEffect(() => {
    load();
  }, [load]);

  const queued = (done: RenewQueued) => {
    const count = done.queued.reduce((n, op) => n + op.domains, 0);
    toast({
      title: t("sslAdmin.certificates.queuedTitle"),
      description:
        t("sslAdmin.certificates.queued", { count }) +
        (done.skipped.length
          ? " " +
            t("sslAdmin.certificates.skipped", {
              list: done.skipped.map((s) => `${s.domain || s.domain_id} (${t(`sslAdmin.skip.${s.reason}`)})`).join(", "),
            })
          : ""),
    });
  };

  const act = async (what: () => Promise<void>) => {
    setBusy(true);
    try {
      await what();
    } catch (err) {
      toast({ title: t("common.error"), description: errorText(err), variant: "destructive" });
    } finally {
      setBusy(false);
    }
  };

  const ids = [...selected];
  const toggle = (id: string) =>
    setSelected((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  const allShown = items.length > 0 && items.every((i) => selected.has(i.domain_id));

  const changeAuto = (enabled: boolean) =>
    act(() =>
      sudo.run(async () => {
        const done = await setAutoSsl(ids, enabled);
        toast({ title: t("sslAdmin.certificates.autoChanged", { count: done.changed }) });
        await load();
      }),
    );

  const revoke = (c: CertificateEntry) =>
    act(() =>
      sudo.run(async () => {
        const done = await revokeCertificate(c.domain_id, reason);
        setRevoking(null);
        if ("operation_id" in done) {
          toast({ title: t("sslAdmin.revoke.pendingTitle"), description: t("sslAdmin.revoke.pending", { domain: c.domain }) });
        } else {
          toast({
            title: t("sslAdmin.revoke.doneTitle"),
            description: t(done.renewing ? "sslAdmin.revoke.renewing" : "sslAdmin.revoke.done", { domain: done.domain }),
          });
        }
        await load();
      }),
    );

  return (
    <div className="space-y-4" data-testid="ssl-certificates">
      <Card>
        <CardContent className="flex flex-col gap-3 p-4 lg:flex-row lg:items-center lg:justify-between">
          <div className="flex flex-wrap items-center gap-2">
            <Input
              className="w-56"
              placeholder={t("sslAdmin.certificates.search")}
              value={q}
              onChange={(e) => {
                setOffset(0);
                setQ(e.target.value);
              }}
              data-testid="ssl-search"
            />
            <select
              className="h-9 rounded-md border border-input bg-background px-3 text-sm"
              value={state}
              onChange={(e) => {
                setOffset(0);
                setState(e.target.value);
              }}
              aria-label={t("sslAdmin.certificates.stateFilter")}
              data-testid="ssl-state-filter"
            >
              <option value="">{t("sslAdmin.certificates.anyState")}</option>
              {["valid", "expiring", "expired", "none"].map((s) => (
                <option key={s} value={s}>
                  {t(`sslAdmin.state.${s}`)}
                </option>
              ))}
            </select>
            <select
              className="h-9 rounded-md border border-input bg-background px-3 text-sm"
              value={kind}
              onChange={(e) => {
                setOffset(0);
                setKind(e.target.value);
              }}
              aria-label={t("sslAdmin.certificates.kindFilter")}
            >
              <option value="">{t("sslAdmin.certificates.anyKind")}</option>
              <option value="acme">{t("sslAdmin.kind.acme")}</option>
              <option value="custom">{t("sslAdmin.kind.custom")}</option>
            </select>
          </div>
          <div className="flex flex-wrap items-center gap-2">
            <Button
              size="sm"
              disabled={busy || ids.length === 0}
              onClick={() => act(async () => queued(await renewCertificates(ids)))}
              data-testid="ssl-renew-selected"
            >
              <RefreshCw className="mr-1 h-4 w-4" />
              {t("sslAdmin.certificates.renewSelected", { count: ids.length })}
            </Button>
            <Button size="sm" variant="outline" disabled={busy || ids.length === 0} onClick={() => changeAuto(false)} data-testid="ssl-auto-off">
              {t("sslAdmin.certificates.autoOff")}
            </Button>
            <Button size="sm" variant="outline" disabled={busy || ids.length === 0} onClick={() => changeAuto(true)} data-testid="ssl-auto-on">
              {t("sslAdmin.certificates.autoOn")}
            </Button>
            <Button size="sm" variant="secondary" disabled={busy} onClick={() => act(async () => queued(await installMissing()))} data-testid="ssl-install-missing">
              <ShieldCheck className="mr-1 h-4 w-4" />
              {t("sslAdmin.certificates.installMissing")}
            </Button>
          </div>
        </CardContent>
      </Card>
      {error ? (
        <Failed message={error} onRetry={load} />
      ) : loading ? (
        <Loading />
      ) : items.length === 0 ? (
        <p className="py-8 text-center text-sm text-muted-foreground">{t("sslAdmin.certificates.empty")}</p>
      ) : (
        <Card>
          <div className="overflow-x-auto">
            <table className="w-full text-sm">
              <thead className="border-b bg-muted/40 text-left text-xs uppercase text-muted-foreground">
                <tr>
                  <th className="p-3">
                    <input
                      type="checkbox"
                      checked={allShown}
                      aria-label={t("sslAdmin.certificates.selectAll")}
                      onChange={() =>
                        setSelected(allShown ? new Set() : new Set(items.map((i) => i.domain_id)))
                      }
                    />
                  </th>
                  <th className="p-3">{t("sslAdmin.certificates.domain")}</th>
                  <th className="p-3">{t("sslAdmin.certificates.account")}</th>
                  <th className="p-3">{t("sslAdmin.certificates.issuer")}</th>
                  <th className="p-3">{t("sslAdmin.certificates.key")}</th>
                  <th className="p-3">{t("sslAdmin.certificates.until")}</th>
                  <th className="p-3">{t("sslAdmin.certificates.state")}</th>
                  <th className="p-3">{t("sslAdmin.certificates.auto")}</th>
                  <th className="p-3" />
                </tr>
              </thead>
              <tbody>
                {items.map((c) => (
                  <tr key={c.domain_id} className="border-b last:border-0" data-testid="ssl-row">
                    <td className="p-3">
                      <input
                        type="checkbox"
                        checked={selected.has(c.domain_id)}
                        onChange={() => toggle(c.domain_id)}
                        aria-label={c.domain}
                      />
                    </td>
                    <td className="p-3 font-medium">
                      {c.domain}
                      {c.ssl.kind === "custom" && (
                        <Badge variant="outline" className="ml-2">
                          {t("sslAdmin.kind.custom")}
                        </Badge>
                      )}
                    </td>
                    <td className="p-3 text-muted-foreground">{c.username}</td>
                    <td className="p-3">{c.ssl.issuer ?? "—"}</td>
                    <td className="p-3">{c.ssl.key_type ?? "—"}</td>
                    <td className="p-3">
                      {day(c.ssl.not_after)}
                      {c.ssl.days_left != null && (
                        <span className="ml-1 text-xs text-muted-foreground">
                          ({t("sslAdmin.certificates.daysLeft", { days: c.ssl.days_left })})
                        </span>
                      )}
                    </td>
                    <td className="p-3">
                      <StateBadge state={c.ssl.state} />
                    </td>
                    <td className="p-3">{c.auto_ssl ? t("sslAdmin.on") : t("sslAdmin.off")}</td>
                    <td className="p-3 text-right">
                      <Button
                        size="sm"
                        variant="ghost"
                        disabled={busy || c.ssl.kind === "custom" || !c.auto_ssl}
                        onClick={() => act(async () => queued(await renewCertificates([c.domain_id])))}
                        title={t("sslAdmin.certificates.renew")}
                      >
                        <RefreshCw className="h-4 w-4" />
                      </Button>
                      <Button
                        size="sm"
                        variant="ghost"
                        disabled={busy || c.ssl.kind === "custom" || !c.auto_ssl || c.ssl.state === "none"}
                        onClick={() => {
                          setReason("key_compromise");
                          setRevoking(c);
                        }}
                        title={t("sslAdmin.revoke.action")}
                        aria-label={t("sslAdmin.revoke.actionFor", { domain: c.domain })}
                        data-testid="ssl-revoke"
                      >
                        <Ban className="h-4 w-4" />
                      </Button>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
          <div className="flex items-center justify-between border-t p-3 text-sm text-muted-foreground">
            <span>{t("sslAdmin.certificates.shown", { from: offset + 1, to: offset + items.length, total })}</span>
            <div className="flex gap-2">
              <Button size="sm" variant="outline" disabled={offset === 0} onClick={() => setOffset(Math.max(0, offset - PAGE))}>
                {t("sslAdmin.previous")}
              </Button>
              <Button size="sm" variant="outline" disabled={offset + items.length >= total} onClick={() => setOffset(offset + PAGE)}>
                {t("sslAdmin.next")}
              </Button>
            </div>
          </div>
        </Card>
      )}
      <Dialog open={revoking !== null} onOpenChange={(open) => !open && setRevoking(null)}>
        <DialogContent data-testid="ssl-revoke-dialog">
          <DialogHeader>
            <DialogTitle>{t("sslAdmin.revoke.title", { domain: revoking?.domain ?? "" })}</DialogTitle>
            <DialogDescription>{t("sslAdmin.revoke.explain")}</DialogDescription>
          </DialogHeader>
          <label className="block space-y-1 text-sm">
            <span className="font-medium">{t("sslAdmin.revoke.reason")}</span>
            <select
              className="h-9 w-full rounded-md border border-input bg-background px-3 text-sm"
              value={reason}
              onChange={(e) => setReason(e.target.value as RevokeReason)}
              data-testid="ssl-revoke-reason"
            >
              {REVOKE_REASONS.map((r) => (
                <option key={r} value={r}>
                  {t(`sslAdmin.revoke.reasons.${r}`)}
                </option>
              ))}
            </select>
          </label>
          <DialogFooter>
            <Button variant="outline" onClick={() => setRevoking(null)} disabled={busy}>
              {t("common.cancel")}
            </Button>
            <Button
              variant="destructive"
              disabled={busy || !revoking}
              onClick={() => revoking && revoke(revoking)}
              data-testid="ssl-revoke-confirm"
            >
              {t("sslAdmin.revoke.confirm")}
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </div>
  );
}

// ------------------------------------------------------------------------------ services

function ChooseDialog({
  nodeId,
  item,
  mailHostname,
  onClose,
  onSaved,
  sudo,
}: {
  nodeId: string;
  item: ServiceCertificateView;
  mailHostname?: string | null;
  onClose: () => void;
  onSaved: () => void;
  sudo: ReturnType<typeof useSudo>;
}) {
  const { t } = useTranslation();
  const { toast } = useToast();
  const isPanel = item.service === "panel";
  const [choice, setChoice] = useState<ServiceChoice>({
    source: (item.source as ServiceChoice["source"]) ?? "automatic",
    host: item.host ?? "",
  });
  const [domains, setDomains] = useState<CertificateEntry[]>([]);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    if (choice.source !== "domain" || domains.length) return;
    listCertificates({ kind: "custom", limit: 200 })
      .then((l) => setDomains(l.items))
      .catch((err) => setError(errorText(err)));
  }, [choice.source, domains.length]);

  const sources: ServiceChoice["source"][] = isPanel
    ? ["automatic", "custom", "domain"]
    : ["automatic", "custom", "domain", "self_signed"];

  const save = async () => {
    setSaving(true);
    setError(null);
    try {
      await sudo.run(async () => {
        await chooseServiceCertificate(nodeId, item.service, choice);
        toast({ title: t("sslAdmin.services.saved", { service: t(`sslAdmin.service.${item.service}`) }) });
        onSaved();
      });
    } catch (err) {
      setError(errorText(err));
    } finally {
      setSaving(false);
    }
  };

  return (
    <Dialog open onOpenChange={(open) => !open && onClose()}>
      <DialogContent className="sm:max-w-lg">
        <DialogHeader>
          <DialogTitle>{t("sslAdmin.services.chooseTitle", { service: t(`sslAdmin.service.${item.service}`) })}</DialogTitle>
          <DialogDescription>{t(`sslAdmin.services.about.${item.service}`)}</DialogDescription>
        </DialogHeader>
        <div className="space-y-4">
          <fieldset className="space-y-2">
            {sources.map((s) => (
              <label key={s} className="flex items-start gap-2 text-sm">
                <input
                  type="radio"
                  name="source"
                  value={s}
                  checked={choice.source === s}
                  onChange={() => setChoice({ ...choice, source: s })}
                  data-testid={`ssl-source-${s}`}
                />
                <span>
                  <span className="font-medium">{t(`sslAdmin.source.${s}`)}</span>
                  <span className="block text-xs text-muted-foreground">{t(`sslAdmin.sourceHelp.${s}`)}</span>
                </span>
              </label>
            ))}
          </fieldset>
          {!isPanel && (
            <label className="block space-y-1 text-sm">
              <span className="font-medium">{t("sslAdmin.services.host")}</span>
              <Input
                value={choice.host ?? ""}
                placeholder={mailHostname ?? "mail.example.com"}
                onChange={(e) => setChoice({ ...choice, host: e.target.value })}
                data-testid="ssl-service-host"
              />
            </label>
          )}
          {choice.source === "custom" && (
            <>
              <label className="block space-y-1 text-sm">
                <span className="font-medium">{t("sslAdmin.services.certificate")}</span>
                <textarea
                  className="h-28 w-full rounded-md border border-input bg-background p-2 font-mono text-xs"
                  value={choice.certificate ?? ""}
                  placeholder="-----BEGIN CERTIFICATE-----"
                  onChange={(e) => setChoice({ ...choice, certificate: e.target.value })}
                  data-testid="ssl-service-certificate"
                />
              </label>
              <label className="block space-y-1 text-sm">
                <span className="font-medium">{t("sslAdmin.services.privateKey")}</span>
                <textarea
                  className="h-28 w-full rounded-md border border-input bg-background p-2 font-mono text-xs"
                  value={choice.privateKey ?? ""}
                  placeholder="-----BEGIN PRIVATE KEY-----"
                  autoComplete="off"
                  spellCheck={false}
                  onChange={(e) => setChoice({ ...choice, privateKey: e.target.value })}
                  data-testid="ssl-service-key"
                />
              </label>
            </>
          )}
          {choice.source === "domain" && (
            <label className="block space-y-1 text-sm">
              <span className="font-medium">{t("sslAdmin.services.domain")}</span>
              <select
                className="h-9 w-full rounded-md border border-input bg-background px-3 text-sm"
                value={choice.domainId ?? ""}
                onChange={(e) => setChoice({ ...choice, domainId: e.target.value })}
                data-testid="ssl-service-domain"
              >
                <option value="">{domains.length ? t("sslAdmin.services.pickDomain") : t("sslAdmin.services.noDomains")}</option>
                {domains.map((d) => (
                  <option key={d.domain_id} value={d.domain_id}>
                    {d.domain} ({d.username})
                  </option>
                ))}
              </select>
            </label>
          )}
          {error && (
            <p className="text-sm text-destructive" role="alert">
              {error}
            </p>
          )}
        </div>
        <DialogFooter>
          <Button variant="outline" onClick={onClose}>
            {t("common.cancel")}
          </Button>
          <Button onClick={save} disabled={saving} data-testid="ssl-service-save">
            {t("sslAdmin.services.save")}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

function ServiceCard({
  item,
  onChoose,
  onReset,
}: {
  item: ServiceCertificateView;
  onChoose: () => void;
  onReset: () => void;
}) {
  const { t } = useTranslation();
  const c = item.certificate;
  return (
    <Card data-testid={`ssl-service-${item.service}`}>
      <div className="flex items-center justify-between border-b bg-muted/40 px-5 py-3">
        <span className="text-sm font-semibold">{t(`sslAdmin.service.${item.service}`)}</span>
        <StateBadge state={item.state} />
      </div>
      <CardContent className="space-y-3 p-5 text-sm">
        <dl className="grid grid-cols-[auto_1fr] gap-x-4 gap-y-1.5">
          <dt className="text-muted-foreground">{t("sslAdmin.services.source")}</dt>
          <dd>{item.source ? t(`sslAdmin.source.${item.source}`) : t(`sslAdmin.services.default.${item.service}`)}</dd>
          {item.host && (
            <>
              <dt className="text-muted-foreground">{t("sslAdmin.services.host")}</dt>
              <dd>{item.host}</dd>
            </>
          )}
          <dt className="text-muted-foreground">{t("sslAdmin.certificates.issuer")}</dt>
          <dd>{c?.issuer ?? "—"}</dd>
          <dt className="text-muted-foreground">{t("sslAdmin.certificates.until")}</dt>
          <dd>{dayOfSeconds(c?.not_after)}</dd>
          <dt className="text-muted-foreground">{t("sslAdmin.certificates.key")}</dt>
          <dd>{c?.key_type ?? "—"}</dd>
          {c && c.names.length > 0 && (
            <>
              <dt className="text-muted-foreground">{t("sslAdmin.services.names")}</dt>
              <dd className="break-words">{c.names.join(", ")}</dd>
            </>
          )}
        </dl>
        {item.error && (
          <p className="rounded-md border border-amber-500/40 bg-amber-500/5 p-2 text-xs" role="status">
            {item.error}
          </p>
        )}
        {!item.reported_at && <p className="text-xs text-muted-foreground">{t("sslAdmin.services.notReported")}</p>}
        <div className="flex gap-2">
          <Button size="sm" onClick={onChoose} data-testid={`ssl-choose-${item.service}`}>
            {t("sslAdmin.services.change")}
          </Button>
          <Button size="sm" variant="outline" onClick={onReset} data-testid={`ssl-reset-${item.service}`}>
            {t("sslAdmin.services.reset")}
          </Button>
        </div>
      </CardContent>
    </Card>
  );
}

function ServicesTab({ sudo }: { sudo: ReturnType<typeof useSudo> }) {
  const { t } = useTranslation();
  const { toast } = useToast();
  const { nodes, nodeId, setNodeId, loading: nodesLoading, error: nodesError } = useNodes();
  const [list, setList] = useState<ServiceCertificateList | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [editing, setEditing] = useState<ServiceCertificateView | null>(null);

  const load = useCallback(async () => {
    if (!nodeId) return;
    setError(null);
    try {
      setList(await listServiceCertificates(nodeId));
    } catch (err) {
      setError(errorText(err));
    }
  }, [nodeId]);

  useEffect(() => {
    load();
  }, [load]);

  if (nodesLoading) return <Loading />;
  if (!nodes.length) return <NoNodes error={nodesError} />;

  const reset = (service: string) =>
    sudo
      .run(async () => {
        await resetServiceCertificate(nodeId, service);
        toast({ title: t("sslAdmin.services.resetDone", { service: t(`sslAdmin.service.${service}`) }) });
        await load();
      })
      .catch((err) => toast({ title: t("common.error"), description: errorText(err), variant: "destructive" }));

  return (
    <div className="space-y-4" data-testid="ssl-services">
      <div className="flex items-center justify-between gap-2">
        <p className="text-sm text-muted-foreground">{t("sslAdmin.services.intro")}</p>
        <NodePicker nodes={nodes} value={nodeId} onChange={setNodeId} />
      </div>
      {error ? (
        <Failed message={error} onRetry={load} />
      ) : !list ? (
        <Loading />
      ) : (
        <div className="grid gap-4 lg:grid-cols-3">
          {list.items.map((item) => (
            <ServiceCard key={item.service} item={item} onChoose={() => setEditing(item)} onReset={() => reset(item.service)} />
          ))}
        </div>
      )}
      {editing && (
        <ChooseDialog
          nodeId={nodeId}
          item={editing}
          mailHostname={list?.mail_hostname}
          sudo={sudo}
          onClose={() => setEditing(null)}
          onSaved={() => {
            setEditing(null);
            load();
          }}
        />
      )}
    </div>
  );
}

// ------------------------------------------------------------------------------ log

function LogTab() {
  const { t } = useTranslation();
  const { nodes, nodeId, setNodeId, loading: nodesLoading, error: nodesError } = useNodes();
  const [domain, setDomain] = useState("");
  const [onlyErrors, setOnlyErrors] = useState(false);
  const [log, setLog] = useState<SslLog | null>(null);
  const [reading, setReading] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const read = useCallback(async () => {
    if (!domain.trim() && !nodeId) return;
    setReading(true);
    setError(null);
    try {
      setLog(await readSslLog({ domain, nodeId, limit: 300 }));
    } catch (err) {
      setError(errorText(err));
    } finally {
      setReading(false);
    }
  }, [domain, nodeId]);

  useEffect(() => {
    if (nodeId && !log) read();
    // Only the first time a node is known.
  }, [nodeId]);

  if (nodesLoading) return <Loading />;
  if (!nodes.length) return <NoNodes error={nodesError} />;

  const entries = (log?.entries ?? []).filter((e) => !onlyErrors || e.level === "error" || e.level === "warn");

  return (
    <div className="space-y-4" data-testid="ssl-log">
      <Card>
        <CardContent className="flex flex-wrap items-center gap-3 p-4">
          <NodePicker nodes={nodes} value={nodeId} onChange={setNodeId} />
          <Input
            className="w-64"
            placeholder={t("sslAdmin.log.domain")}
            value={domain}
            onChange={(e) => setDomain(e.target.value)}
            data-testid="ssl-log-domain"
          />
          <label className="flex items-center gap-2 text-sm">
            <input type="checkbox" checked={onlyErrors} onChange={(e) => setOnlyErrors(e.target.checked)} />
            {t("sslAdmin.log.onlyErrors")}
          </label>
          <Button size="sm" onClick={read} disabled={reading} data-testid="ssl-log-read">
            <RefreshCw className={`mr-1 h-4 w-4 ${reading ? "animate-spin" : ""}`} />
            {t("sslAdmin.log.read")}
          </Button>
        </CardContent>
      </Card>
      {error ? (
        <Failed message={error} onRetry={read} />
      ) : !log ? (
        <Loading />
      ) : !log.available ? (
        <p className="rounded-md border p-4 text-sm" role="status">
          {t("sslAdmin.log.unavailable")}
        </p>
      ) : entries.length === 0 ? (
        <p className="py-8 text-center text-sm text-muted-foreground">{t("sslAdmin.log.empty")}</p>
      ) : (
        <Card>
          <div className="overflow-x-auto">
            <table className="w-full text-sm">
              <thead className="border-b bg-muted/40 text-left text-xs uppercase text-muted-foreground">
                <tr>
                  <th className="p-3">{t("sslAdmin.log.at")}</th>
                  <th className="p-3">{t("sslAdmin.log.level")}</th>
                  <th className="p-3">{t("sslAdmin.certificates.domain")}</th>
                  <th className="p-3">{t("sslAdmin.log.message")}</th>
                </tr>
              </thead>
              <tbody>
                {entries.map((e, i) => (
                  <tr key={`${e.at_ms}-${i}`} className="border-b align-top last:border-0" data-testid="ssl-log-row">
                    <td className="whitespace-nowrap p-3 text-muted-foreground">{new Date(e.at_ms).toLocaleString()}</td>
                    <td className="p-3">
                      <Badge variant={e.level === "error" ? "destructive" : e.level === "warn" ? "secondary" : "outline"}>{e.level}</Badge>
                    </td>
                    <td className="p-3">{e.domain ?? "—"}</td>
                    <td className="p-3">
                      {e.message}
                      {e.error && <span className="mt-1 block text-xs text-destructive">{e.error}</span>}
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
          {log.partial && <p className="border-t p-3 text-xs text-muted-foreground">{t("sslAdmin.log.partial")}</p>}
        </Card>
      )}
    </div>
  );
}

// ------------------------------------------------------------------------------ settings

function SettingsTab() {
  const { t } = useTranslation();
  const { toast } = useToast();
  const [keyType, setKeyType] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);

  useEffect(() => {
    readKeyType()
      .then(setKeyType)
      .catch((err) => setError(errorText(err)));
  }, []);

  if (error) return <Failed message={error} />;
  if (keyType === null) return <Loading />;

  const save = async () => {
    setSaving(true);
    try {
      await saveKeyType(keyType);
      toast({ title: t("sslAdmin.settings.saved") });
    } catch (err) {
      toast({ title: t("common.error"), description: errorText(err), variant: "destructive" });
    } finally {
      setSaving(false);
    }
  };

  return (
    <Card data-testid="ssl-settings">
      <CardContent className="space-y-4 p-5">
        <div>
          <h2 className="text-sm font-semibold">{t("sslAdmin.settings.keyType")}</h2>
          <p className="text-sm text-muted-foreground">{t("sslAdmin.settings.keyTypeHelp")}</p>
        </div>
        <fieldset className="space-y-2">
          {KEY_TYPES.map((k) => (
            <label key={k} className="flex items-center gap-2 text-sm">
              <input type="radio" name="key-type" value={k} checked={keyType === k} onChange={() => setKeyType(k)} data-testid={`ssl-key-${k}`} />
              {t(`sslAdmin.keyType.${k}`)}
            </label>
          ))}
        </fieldset>
        <Button onClick={save} disabled={saving} data-testid="ssl-key-save">
          {t("sslAdmin.settings.save")}
        </Button>
      </CardContent>
    </Card>
  );
}

// ------------------------------------------------------------------------------ page

/** The panel's SSL for administrators: every domain's certificate, the services' certificates,
 * the web server's SSL log and the kind of key new certificates get. */
export function AdminSslPage() {
  const { t } = useTranslation();
  const [tab, setTab] = useState<Tab>("certificates");
  const sudo = useSudo();
  const tabs: { id: Tab; icon: React.ReactNode }[] = [
    { id: "certificates", icon: <Lock className="h-4 w-4" /> },
    { id: "services", icon: <Server className="h-4 w-4" /> },
    { id: "log", icon: <ScrollText className="h-4 w-4" /> },
    { id: "settings", icon: <Settings2 className="h-4 w-4" /> },
  ];
  return (
    <div className="space-y-4 p-4 md:p-6">
      <UtilityHeader icon={<KeyRound className="h-5 w-5" />} title={t("sslAdmin.title")} subtitle={t("sslAdmin.subtitle")} />
      <div className="flex flex-wrap gap-1 border-b" role="tablist">
        {tabs.map((x) => (
          <button
            key={x.id}
            role="tab"
            aria-selected={tab === x.id}
            className={`-mb-px flex items-center gap-1.5 border-b-2 px-3 py-2 text-sm ${
              tab === x.id ? "border-primary font-medium text-foreground" : "border-transparent text-muted-foreground hover:text-foreground"
            }`}
            onClick={() => setTab(x.id)}
            data-testid={`ssl-tab-${x.id}`}
          >
            {x.icon}
            {t(`sslAdmin.tab.${x.id}`)}
          </button>
        ))}
      </div>
      {tab === "certificates" && <CertificatesTab sudo={sudo} />}
      {tab === "services" && <ServicesTab sudo={sudo} />}
      {tab === "log" && <LogTab />}
      {tab === "settings" && <SettingsTab />}
      <SudoConfirmModal
        open={sudo.pending !== null}
        onOpenChange={(open) => !open && sudo.setPending(null)}
        title={t("sslAdmin.sudo.title")}
        description={t("sslAdmin.sudo.description")}
        onConfirm={async (password) => {
          await confirmPassword(password);
          const again = sudo.pending;
          sudo.setPending(null);
          if (again) await again();
        }}
      />
    </div>
  );
}
