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
import { ArrowRightLeft, Globe, List, Network, Plus, RefreshCw, Server, Trash2 } from "lucide-react";
import { Failed, Loading, NoNodes, NodePicker, UtilityHeader, useNodes } from "../server-utilities/parts";
import { SudoConfirmModal } from "../server-tools/SudoConfirmModal";
import {
  addIps,
  assignIps,
  checkHostname,
  confirmPassword,
  deleteIps,
  getResolvers,
  isPending,
  listDomainIps,
  listIps,
  migrateIps,
  needsReauth,
  parsePairs,
  previewMigration,
  rescanIps,
  setHostname,
  setResolvers,
  updateIp,
  type DomainIpView,
  type HostnameCheck,
  type IpChanges,
  type IpMigration,
  type IpView,
  type ResolversView,
} from "./api";

type Tab = "ips" | "domains" | "migrate" | "server";
const PAGE = 50;

/** The message of an error, with the first field error's words when there is one. */
const errorText = (err: unknown) => {
  const e = err as Error & { details?: { errors?: { message?: string }[] } };
  const field = e?.details?.errors?.[0]?.message;
  return field ? `${e.message}: ${field}` : e?.message || String(err);
};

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
type Sudo = ReturnType<typeof useSudo>;

/** Runs an action, says so when it fails. */
function useAct() {
  const { t } = useTranslation();
  const { toast } = useToast();
  const [busy, setBusy] = useState(false);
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
  return { busy, act, toast };
}

// ------------------------------------------------------------------------------ IP list

function AddIpsDialog({
  nodeId,
  open,
  onOpenChange,
  sudo,
  onAdded,
}: {
  nodeId: string;
  open: boolean;
  onOpenChange: (open: boolean) => void;
  sudo: Sudo;
  onAdded: () => void;
}) {
  const { t } = useTranslation();
  const { busy, act, toast } = useAct();
  const [text, setText] = useState("");
  const [network, setNetwork] = useState("");
  const [count, setCount] = useState("");
  const [kind, setKind] = useState<"shared" | "dedicated">("shared");
  const [note, setNote] = useState("");
  const [configure, setConfigure] = useState(false);

  const submit = () =>
    act(() =>
      sudo.run(async () => {
        const done = await addIps(nodeId, {
          addresses: text.split("\n"),
          generate: network.trim() ? { network: network.trim(), count: Number(count) || 0 } : null,
          kind,
          note,
          configure,
        });
        toast({
          title: t("networking.ips.addedTitle"),
          description: t("networking.ips.added", { count: done.added.length, skipped: done.skipped.length }),
        });
        setText("");
        setNetwork("");
        setCount("");
        onOpenChange(false);
        onAdded();
      }),
    );

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent>
        <DialogHeader>
          <DialogTitle>{t("networking.ips.addTitle")}</DialogTitle>
          <DialogDescription>{t("networking.ips.addHelp")}</DialogDescription>
        </DialogHeader>
        <div className="space-y-3">
          <label className="block text-sm">
            {t("networking.ips.addresses")}
            <textarea
              className="mt-1 h-28 w-full rounded-md border bg-background p-2 font-mono text-sm"
              value={text}
              onChange={(e) => setText(e.target.value)}
              placeholder={"203.0.113.10\n203.0.113.20-203.0.113.30\n203.0.113.64/28\n2001:db8::10"}
              data-testid="net-add-addresses"
            />
          </label>
          <div className="grid grid-cols-3 gap-2">
            <label className="col-span-2 block text-sm">
              {t("networking.ips.generateNetwork")}
              <Input value={network} onChange={(e) => setNetwork(e.target.value)} placeholder="2001:db8:1::/64" data-testid="net-add-network" />
            </label>
            <label className="block text-sm">
              {t("networking.ips.generateCount")}
              <Input value={count} onChange={(e) => setCount(e.target.value)} inputMode="numeric" data-testid="net-add-count" />
            </label>
          </div>
          <div className="flex flex-wrap items-center gap-4 text-sm">
            <label className="flex items-center gap-2">
              <input type="radio" checked={kind === "shared"} onChange={() => setKind("shared")} />
              {t("networking.kind.shared")}
            </label>
            <label className="flex items-center gap-2">
              <input type="radio" checked={kind === "dedicated"} onChange={() => setKind("dedicated")} data-testid="net-add-dedicated" />
              {t("networking.kind.dedicated")}
            </label>
          </div>
          <label className="block text-sm">
            {t("networking.ips.note")}
            <Input value={note} onChange={(e) => setNote(e.target.value)} maxLength={500} />
          </label>
          <label className="flex items-start gap-2 text-sm">
            <input type="checkbox" checked={configure} onChange={(e) => setConfigure(e.target.checked)} data-testid="net-add-configure" />
            <span>
              {t("networking.ips.configure")}
              <span className="block text-xs text-muted-foreground">{t("networking.ips.configureHelp")}</span>
            </span>
          </label>
        </div>
        <DialogFooter>
          <Button variant="outline" onClick={() => onOpenChange(false)}>
            {t("common.cancel")}
          </Button>
          <Button onClick={submit} disabled={busy || (!text.trim() && !network.trim())} data-testid="net-add-submit">
            {t("networking.ips.add")}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

function IpsTab({ nodeId, sudo }: { nodeId: string; sudo: Sudo }) {
  const { t } = useTranslation();
  const { busy, act, toast } = useAct();
  const [q, setQ] = useState("");
  const [items, setItems] = useState<IpView[]>([]);
  const [selected, setSelected] = useState<Set<string>>(new Set());
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [adding, setAdding] = useState(false);

  const load = useCallback(async () => {
    setLoading(true);
    setError(null);
    try {
      setItems((await listIps({ nodeId, q })).items);
      setSelected(new Set());
    } catch (err) {
      setError(errorText(err));
    } finally {
      setLoading(false);
    }
  }, [nodeId, q]);

  useEffect(() => {
    load();
  }, [load]);

  const change = (ip: IpView, changes: IpChanges) =>
    act(async () => {
      await updateIp(ip.id, changes);
      await load();
    });

  const toggle = (id: string) =>
    setSelected((s) => {
      const next = new Set(s);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });

  return (
    <div className="space-y-3">
      <div className="flex flex-wrap items-center gap-2">
        <Input className="max-w-xs" placeholder={t("networking.ips.search")} value={q} onChange={(e) => setQ(e.target.value)} data-testid="net-ips-search" />
        <Button variant="outline" disabled={busy} onClick={() => act(async () => setItems((await rescanIps(nodeId)).items))} data-testid="net-ips-rescan">
          <RefreshCw className="mr-1 h-4 w-4" />
          {t("networking.ips.rescan")}
        </Button>
        <Button onClick={() => setAdding(true)} data-testid="net-ips-add">
          <Plus className="mr-1 h-4 w-4" />
          {t("networking.ips.add")}
        </Button>
        <Button
          variant="destructive"
          disabled={busy || selected.size === 0}
          onClick={() =>
            act(() =>
              sudo.run(async () => {
                await deleteIps([...selected]);
                toast({ title: t("networking.ips.deleted", { count: selected.size }) });
                await load();
              }),
            )
          }
          data-testid="net-ips-delete"
        >
          <Trash2 className="mr-1 h-4 w-4" />
          {t("networking.ips.delete", { count: selected.size })}
        </Button>
      </div>
      {loading ? (
        <Loading />
      ) : error ? (
        <Failed message={error} onRetry={load} />
      ) : items.length === 0 ? (
        <p className="py-6 text-center text-sm text-muted-foreground">{t("networking.ips.empty")}</p>
      ) : (
        <div className="overflow-x-auto rounded-md border">
          <table className="w-full text-sm">
            <thead className="bg-muted/50 text-left text-xs text-muted-foreground">
              <tr>
                <th className="w-8 p-2" />
                <th className="p-2">{t("networking.ips.address")}</th>
                <th className="p-2">{t("networking.ips.interface")}</th>
                <th className="p-2">{t("networking.ips.kind")}</th>
                <th className="p-2">{t("networking.ips.usage")}</th>
                <th className="p-2">{t("networking.ips.state")}</th>
                <th className="p-2" />
              </tr>
            </thead>
            <tbody>
              {items.map((ip) => (
                <tr key={ip.id} className="border-t" data-testid="net-ip-row">
                  <td className="p-2">
                    <input type="checkbox" aria-label={ip.address} checked={selected.has(ip.id)} onChange={() => toggle(ip.id)} />
                  </td>
                  <td className="p-2 font-mono">
                    {ip.address}/{ip.prefix}
                    {ip.is_main && (
                      <Badge className="ml-2" data-testid="net-ip-main">
                        {t("networking.ips.main")}
                      </Badge>
                    )}
                    {ip.note && <span className="block text-xs text-muted-foreground">{ip.note}</span>}
                  </td>
                  <td className="p-2">{ip.interface ?? "—"}</td>
                  <td className="p-2">{t(`networking.kind.${ip.kind}`)}</td>
                  <td className="p-2">{t("networking.ips.usageCount", { domains: ip.domains, accounts: ip.accounts })}</td>
                  <td className="p-2 space-x-1">
                    {!ip.enabled && <Badge variant="destructive">{t("networking.ips.off")}</Badge>}
                    {ip.locked && <Badge variant="secondary">{t("networking.ips.locked")}</Badge>}
                    {ip.on_interface ? (
                      <Badge variant="outline">{t("networking.ips.onInterface")}</Badge>
                    ) : (
                      <Badge variant="outline">{t("networking.ips.notSeen")}</Badge>
                    )}
                    {ip.config_error && (
                      <span className="block text-xs text-destructive" data-testid="net-ip-error">
                        {ip.config_error}
                      </span>
                    )}
                  </td>
                  <td className="p-2 whitespace-nowrap text-right">
                    {!ip.is_main && ip.enabled && ip.kind === "shared" && (
                      <Button size="sm" variant="ghost" disabled={busy} onClick={() => change(ip, { main: true })} data-testid="net-ip-make-main">
                        {t("networking.ips.makeMain")}
                      </Button>
                    )}
                    <Button size="sm" variant="ghost" disabled={busy} onClick={() => change(ip, { locked: !ip.locked })}>
                      {ip.locked ? t("networking.ips.unlock") : t("networking.ips.lock")}
                    </Button>
                    {!ip.is_main && (
                      <Button size="sm" variant="ghost" disabled={busy} onClick={() => change(ip, { enabled: !ip.enabled })} data-testid="net-ip-toggle">
                        {ip.enabled ? t("networking.ips.switchOff") : t("networking.ips.switchOn")}
                      </Button>
                    )}
                    {!ip.is_main && (
                      <Button
                        size="sm"
                        variant="ghost"
                        disabled={busy}
                        onClick={() => change(ip, { kind: ip.kind === "shared" ? "dedicated" : "shared" })}
                      >
                        {ip.kind === "shared" ? t("networking.ips.makeDedicated") : t("networking.ips.makeShared")}
                      </Button>
                    )}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
      <AddIpsDialog nodeId={nodeId} open={adding} onOpenChange={setAdding} sudo={sudo} onAdded={load} />
    </div>
  );
}

// ----------------------------------------------------------------------- domain addresses

function DomainsTab({ nodeId }: { nodeId: string }) {
  const { t } = useTranslation();
  const { busy, act, toast } = useAct();
  const [q, setQ] = useState("");
  const [offset, setOffset] = useState(0);
  const [items, setItems] = useState<DomainIpView[]>([]);
  const [total, setTotal] = useState(0);
  const [ips, setIps] = useState<IpView[]>([]);
  const [selected, setSelected] = useState<Set<string>>(new Set());
  const [ipv4, setIpv4] = useState("");
  const [ipv6, setIpv6] = useState("");
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);

  const load = useCallback(async () => {
    setLoading(true);
    setError(null);
    try {
      const [list, addresses] = await Promise.all([
        listDomainIps({ nodeId, q, offset, limit: PAGE }),
        listIps({ nodeId }),
      ]);
      setItems(list.items);
      setTotal(list.total);
      setIps(addresses.items.filter((i) => i.enabled));
      setSelected(new Set());
    } catch (err) {
      setError(errorText(err));
    } finally {
      setLoading(false);
    }
  }, [nodeId, q, offset]);

  useEffect(() => {
    load();
  }, [load]);

  const choices = (family: number) => ips.filter((i) => i.family === family);
  const assignable = items.filter((d) => d.kind !== "sub");

  return (
    <div className="space-y-3">
      <div className="flex flex-wrap items-end gap-2">
        <Input
          className="max-w-xs"
          placeholder={t("networking.domains.search")}
          value={q}
          onChange={(e) => {
            setOffset(0);
            setQ(e.target.value);
          }}
          data-testid="net-domains-search"
        />
        <label className="text-sm">
          IPv4
          <select className="ml-1 rounded-md border bg-background p-1.5 text-sm" value={ipv4} onChange={(e) => setIpv4(e.target.value)} data-testid="net-domains-ipv4">
            <option value="">{t("networking.domains.keep")}</option>
            <option value="main">{t("networking.domains.mainAddress")}</option>
            {choices(4).map((i) => (
              <option key={i.id} value={i.id}>
                {i.address}
                {i.kind === "dedicated" ? ` (${t("networking.kind.dedicated")})` : ""}
              </option>
            ))}
          </select>
        </label>
        <label className="text-sm">
          IPv6
          <select className="ml-1 rounded-md border bg-background p-1.5 text-sm" value={ipv6} onChange={(e) => setIpv6(e.target.value)} data-testid="net-domains-ipv6">
            <option value="">{t("networking.domains.keep")}</option>
            <option value="main">{t("networking.domains.mainAddress")}</option>
            {choices(6).map((i) => (
              <option key={i.id} value={i.id}>
                {i.address}
              </option>
            ))}
          </select>
        </label>
        <Button
          disabled={busy || selected.size === 0 || (!ipv4 && !ipv6)}
          onClick={() =>
            act(async () => {
              const done = await assignIps([...selected], ipv4, ipv6);
              toast({ title: t("networking.domains.assigned", { count: done.changed.length }) });
              await load();
            })
          }
          data-testid="net-domains-assign"
        >
          {t("networking.domains.assign", { count: selected.size })}
        </Button>
      </div>
      <p className="text-xs text-muted-foreground">{t("networking.domains.help")}</p>
      {loading ? (
        <Loading />
      ) : error ? (
        <Failed message={error} onRetry={load} />
      ) : items.length === 0 ? (
        <p className="py-6 text-center text-sm text-muted-foreground">{t("networking.domains.empty")}</p>
      ) : (
        <div className="overflow-x-auto rounded-md border">
          <table className="w-full text-sm">
            <thead className="bg-muted/50 text-left text-xs text-muted-foreground">
              <tr>
                <th className="w-8 p-2">
                  <input
                    type="checkbox"
                    aria-label={t("networking.domains.all")}
                    checked={assignable.length > 0 && assignable.every((d) => selected.has(d.domain_id))}
                    onChange={(e) => setSelected(e.target.checked ? new Set(assignable.map((d) => d.domain_id)) : new Set())}
                  />
                </th>
                <th className="p-2">{t("networking.domains.domain")}</th>
                <th className="p-2">{t("networking.domains.account")}</th>
                <th className="p-2">IPv4</th>
                <th className="p-2">IPv6</th>
              </tr>
            </thead>
            <tbody>
              {items.map((d) => (
                <tr key={d.domain_id} className="border-t" data-testid="net-domain-row">
                  <td className="p-2">
                    {d.kind !== "sub" && (
                      <input
                        type="checkbox"
                        aria-label={d.fqdn}
                        checked={selected.has(d.domain_id)}
                        onChange={() =>
                          setSelected((s) => {
                            const next = new Set(s);
                            if (next.has(d.domain_id)) next.delete(d.domain_id);
                            else next.add(d.domain_id);
                            return next;
                          })
                        }
                      />
                    )}
                  </td>
                  <td className="p-2">
                    {d.fqdn}
                    {d.kind === "sub" && <span className="ml-2 text-xs text-muted-foreground">{t("networking.domains.followsParent")}</span>}
                  </td>
                  <td className="p-2">{d.username}</td>
                  <td className="p-2 font-mono">
                    {d.ipv4 ?? "—"}
                    {!d.ipv4_id && d.ipv4 && <span className="ml-1 text-xs text-muted-foreground">({t("networking.domains.main")})</span>}
                  </td>
                  <td className="p-2 font-mono">{d.ipv6 ?? "—"}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
      {total > PAGE && (
        <div className="flex items-center justify-end gap-2 text-sm">
          <Button size="sm" variant="outline" disabled={offset === 0} onClick={() => setOffset(Math.max(0, offset - PAGE))}>
            {t("networking.domains.previous")}
          </Button>
          <span>
            {offset + 1}–{Math.min(offset + PAGE, total)} / {total}
          </span>
          <Button size="sm" variant="outline" disabled={offset + PAGE >= total} onClick={() => setOffset(offset + PAGE)}>
            {t("common.next")}
          </Button>
        </div>
      )}
    </div>
  );
}

// ---------------------------------------------------------------------------- migration

function MigrateTab({ nodeId, sudo }: { nodeId: string; sudo: Sudo }) {
  const { t } = useTranslation();
  const { busy, act, toast } = useAct();
  const [text, setText] = useState("");
  const [plan, setPlan] = useState<IpMigration | null>(null);

  useEffect(() => setPlan(null), [nodeId, text]);

  const pairs = parsePairs(text);
  return (
    <div className="space-y-3">
      <p className="text-sm text-muted-foreground">{t("networking.migrate.help")}</p>
      <textarea
        className="h-28 w-full max-w-xl rounded-md border bg-background p-2 font-mono text-sm"
        value={text}
        onChange={(e) => setText(e.target.value)}
        placeholder={"203.0.113.7 198.51.100.7\n203.0.113.16/29 198.51.100.16/29"}
        data-testid="net-migrate-pairs"
      />
      <div className="flex gap-2">
        <Button variant="outline" disabled={busy || pairs.length === 0} onClick={() => act(async () => setPlan(await previewMigration(nodeId, pairs)))} data-testid="net-migrate-preview">
          {t("networking.migrate.preview")}
        </Button>
        <Button
          variant="destructive"
          disabled={busy || !plan || plan.applied}
          onClick={() =>
            act(() =>
              sudo.run(async () => {
                const done = await migrateIps(nodeId, pairs);
                setPlan(done);
                toast({ title: t("networking.migrate.done", { count: done.moves.length, zones: done.zones }) });
              }),
            )
          }
          data-testid="net-migrate-apply"
        >
          {t("networking.migrate.apply")}
        </Button>
      </div>
      {plan && (
        <Card data-testid="net-migrate-plan">
          <CardContent className="space-y-2 p-4 text-sm">
            <p className="font-medium">
              {plan.applied ? t("networking.migrate.applied") : t("networking.migrate.willChange")}{" "}
              {t("networking.migrate.zones", { count: plan.zones })}
            </p>
            <table className="w-full">
              <thead className="text-left text-xs text-muted-foreground">
                <tr>
                  <th className="p-1">{t("networking.migrate.from")}</th>
                  <th className="p-1">{t("networking.migrate.to")}</th>
                  <th className="p-1">{t("networking.migrate.domains")}</th>
                  <th className="p-1">{t("networking.migrate.records")}</th>
                </tr>
              </thead>
              <tbody>
                {plan.moves.map((m) => (
                  <tr key={m.from} className="border-t" data-testid="net-migrate-move">
                    <td className="p-1 font-mono">
                      {m.from}
                      {m.is_main && <Badge className="ml-1">{t("networking.ips.main")}</Badge>}
                    </td>
                    <td className="p-1 font-mono">
                      {m.to}
                      {!m.to_on_server && (
                        <span className="block text-xs text-amber-600" data-testid="net-migrate-not-on-server">
                          {t("networking.migrate.notOnServer")}
                        </span>
                      )}
                    </td>
                    <td className="p-1">
                      {m.domains}
                      {m.accounts.length > 0 && <span className="block text-xs text-muted-foreground">{m.accounts.join(", ")}</span>}
                    </td>
                    <td className="p-1">{t("networking.migrate.recordCount", { records: m.records, spf: m.spf_records })}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </CardContent>
        </Card>
      )}
    </div>
  );
}

// ------------------------------------------------------------------ host name and resolvers

function ServerTab({ nodeId, sudo }: { nodeId: string; sudo: Sudo }) {
  const { t } = useTranslation();
  const { busy, act, toast } = useAct();
  const [name, setName] = useState("");
  const [check, setCheck] = useState<HostnameCheck | null>(null);
  const [resolvers, setResolverView] = useState<ResolversView | null>(null);
  const [servers, setServers] = useState<string[]>(["", "", ""]);
  const [resolverError, setResolverError] = useState<string | null>(null);

  const loadResolvers = useCallback(async () => {
    setResolverError(null);
    try {
      const now = await getResolvers(nodeId);
      setResolverView(now);
      setServers([0, 1, 2].map((i) => now.servers[i] ?? ""));
    } catch (err) {
      setResolverError(errorText(err));
    }
  }, [nodeId]);

  useEffect(() => {
    setCheck(null);
    setResolverView(null);
    loadResolvers();
  }, [loadResolvers]);

  return (
    <div className="grid gap-4 lg:grid-cols-2">
      <Card data-testid="net-hostname">
        <CardContent className="space-y-3 p-5">
          <div>
            <h2 className="text-sm font-semibold">{t("networking.hostname.title")}</h2>
            <p className="text-sm text-muted-foreground">{t("networking.hostname.help")}</p>
          </div>
          <Input
            value={name}
            onChange={(e) => {
              setName(e.target.value);
              setCheck(null);
            }}
            placeholder="server1.example.com"
            data-testid="net-hostname-input"
          />
          <div className="flex gap-2">
            <Button variant="outline" disabled={busy || !name.trim()} onClick={() => act(async () => setCheck(await checkHostname(nodeId, name)))} data-testid="net-hostname-check">
              {t("networking.hostname.check")}
            </Button>
            <Button
              disabled={busy || !name.trim()}
              onClick={() =>
                act(() =>
                  sudo.run(async () => {
                    const done = await setHostname(nodeId, name);
                    if (isPending(done)) {
                      toast({ title: t("networking.pending") });
                      return;
                    }
                    setCheck(done.check);
                    toast({
                      title: t("networking.hostname.saved", { name: done.name }),
                      description:
                        (done.mail_server_renamed ? t("networking.hostname.mailFollows") + " " : "") +
                        (done.certificates_renamed ? t("networking.hostname.certsFollow", { count: done.certificates_renamed }) : ""),
                    });
                  }),
                )
              }
              data-testid="net-hostname-save"
            >
              {t("networking.hostname.save")}
            </Button>
          </div>
          {check && (
            <div className="space-y-1 text-sm" data-testid="net-hostname-result">
              <p>
                {check.name}: {check.addresses.length ? check.addresses.join(", ") : t("networking.hostname.noAddress")}
              </p>
              {check.reverse.map((r) => (
                <p key={r.address} className="text-muted-foreground">
                  PTR {r.address}: {r.names.length ? r.names.join(", ") : "—"}
                </p>
              ))}
              {check.warnings.length === 0 ? (
                <p className="text-green-700" data-testid="net-hostname-ok">
                  {t("networking.hostname.allGood")}
                </p>
              ) : (
                <ul className="list-disc pl-5 text-amber-700">
                  {check.warnings.map((w) => (
                    <li key={w} data-testid="net-hostname-warning">
                      {w}
                    </li>
                  ))}
                </ul>
              )}
            </div>
          )}
        </CardContent>
      </Card>
      <Card data-testid="net-resolvers">
        <CardContent className="space-y-3 p-5">
          <div>
            <h2 className="text-sm font-semibold">{t("networking.resolvers.title")}</h2>
            <p className="text-sm text-muted-foreground">{t("networking.resolvers.help")}</p>
          </div>
          {resolverError && <Failed message={resolverError} onRetry={loadResolvers} />}
          {resolvers && (
            <p className="text-xs text-muted-foreground" data-testid="net-resolvers-via">
              {t("networking.resolvers.via", { via: resolvers.via })}
            </p>
          )}
          {servers.map((s, i) => (
            <Input
              key={i}
              value={s}
              onChange={(e) => setServers((all) => all.map((x, j) => (j === i ? e.target.value : x)))}
              placeholder={["1.1.1.1", "9.9.9.9", "2606:4700:4700::1111"][i]}
              data-testid={`net-resolver-${i}`}
            />
          ))}
          <Button
            disabled={busy || servers.every((s) => !s.trim())}
            onClick={() =>
              act(() =>
                sudo.run(async () => {
                  const done = await setResolvers(nodeId, servers);
                  if (isPending(done)) {
                    toast({ title: t("networking.pending") });
                    return;
                  }
                  setResolverView(done);
                  toast({ title: t("networking.resolvers.saved") });
                }),
              )
            }
            data-testid="net-resolvers-save"
          >
            {t("networking.resolvers.save")}
          </Button>
        </CardContent>
      </Card>
    </div>
  );
}

// ------------------------------------------------------------------------------ page

/** Networking for administrators: every server's addresses, which address each domain is served
 * on, moving a server to new addresses, and its host name and resolvers. */
export function NetworkingPage() {
  const { t } = useTranslation();
  const [tab, setTab] = useState<Tab>("ips");
  const sudo = useSudo();
  const { nodes, nodeId, setNodeId, loading, error } = useNodes();
  const tabs: { id: Tab; icon: React.ReactNode }[] = [
    { id: "ips", icon: <List className="h-4 w-4" /> },
    { id: "domains", icon: <Globe className="h-4 w-4" /> },
    { id: "migrate", icon: <ArrowRightLeft className="h-4 w-4" /> },
    { id: "server", icon: <Server className="h-4 w-4" /> },
  ];
  return (
    <div className="space-y-4 p-4 md:p-6">
      <UtilityHeader icon={<Network className="h-5 w-5" />} title={t("networking.title")} subtitle={t("networking.subtitle")}>
        {nodes.length > 0 && <NodePicker nodes={nodes} value={nodeId} onChange={setNodeId} />}
      </UtilityHeader>
      {loading ? (
        <Loading />
      ) : !nodeId ? (
        <NoNodes error={error} />
      ) : (
        <>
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
                data-testid={`net-tab-${x.id}`}
              >
                {x.icon}
                {t(`networking.tab.${x.id}`)}
              </button>
            ))}
          </div>
          {tab === "ips" && <IpsTab nodeId={nodeId} sudo={sudo} />}
          {tab === "domains" && <DomainsTab nodeId={nodeId} />}
          {tab === "migrate" && <MigrateTab nodeId={nodeId} sudo={sudo} />}
          {tab === "server" && <ServerTab nodeId={nodeId} sudo={sudo} />}
        </>
      )}
      <SudoConfirmModal
        open={sudo.pending !== null}
        onOpenChange={(open) => !open && sudo.setPending(null)}
        title={t("networking.sudo.title")}
        description={t("networking.sudo.description")}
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
