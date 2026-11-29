import React, { useCallback, useEffect, useMemo, useState } from "react";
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
import { Gauge, RefreshCw, Search } from "lucide-react";

/** A domain as the administrator's list gives it. */
interface DomainRow {
  id: string;
  fqdn: string;
  unicode?: string;
  tenant_username?: string | null;
  status: string;
}

/** `GET/PUT /api/v1/admin/domains/{id}/policy`. */
interface Policy {
  rate_limit_per_second?: number | null;
  headers?: { name: string; value: string }[];
}

const enc = encodeURIComponent;

/**
 * Requests per second one visitor may make, per domain (the web server answers 429 above it).
 * The limit is part of each domain's policy; changing it asks for the password.
 */
export function RateLimitsPage() {
  const { t } = useTranslation();
  const { toast } = useToast();
  const [domains, setDomains] = useState<DomainRow[] | null>(null);
  const [policies, setPolicies] = useState<Record<string, Policy>>({});
  const [error, setError] = useState<string | null>(null);
  const [query, setQuery] = useState("");
  const [editing, setEditing] = useState<DomainRow | null>(null);
  const [limit, setLimit] = useState("");
  const [password, setPassword] = useState("");
  const [saving, setSaving] = useState(false);

  const load = useCallback(async () => {
    try {
      const res = await apiFetch<{ items: DomainRow[] }>("/api/v1/admin/domains?limit=200");
      setDomains(res.items);
      setError(null);
      const found: Record<string, Policy> = {};
      // A handful at a time: one request per domain.
      for (let i = 0; i < res.items.length; i += 8) {
        await Promise.all(
          res.items.slice(i, i + 8).map(async (d) => {
            try {
              found[d.id] = await apiFetch<Policy>(`/api/v1/admin/domains/${enc(d.id)}/policy`);
            } catch {
              found[d.id] = {};
            }
          }),
        );
      }
      setPolicies(found);
    } catch (err: any) {
      setError(err?.message || t("rateLimits.loadError", "The domains could not be loaded."));
    }
  }, [t]);

  useEffect(() => {
    void load();
  }, [load]);

  const shown = useMemo(() => {
    const q = query.trim().toLowerCase();
    return (domains ?? []).filter(
      (d) => !q || d.fqdn.toLowerCase().includes(q) || (d.tenant_username ?? "").toLowerCase().includes(q),
    );
  }, [domains, query]);

  const open = (d: DomainRow) => {
    setEditing(d);
    setLimit(String(policies[d.id]?.rate_limit_per_second ?? ""));
    setPassword("");
  };

  const save = async () => {
    if (!editing) return;
    const value = limit.trim() === "" ? null : Number(limit);
    if (value !== null && (!Number.isInteger(value) || value < 1 || value > 1000)) {
      toast({ title: t("rateLimits.range", "Use 1 to 1000 requests a second, or leave it empty for no limit."), variant: "destructive" });
      return;
    }
    setSaving(true);
    try {
      await apiFetch("/api/v1/auth/sudo", { method: "POST", body: JSON.stringify({ password }) });
      const current = policies[editing.id] ?? {};
      const next: Policy = { headers: current.headers ?? [], rate_limit_per_second: value };
      const saved = await apiFetch<Policy>(`/api/v1/admin/domains/${enc(editing.id)}/policy`, {
        method: "PUT",
        body: JSON.stringify(next),
      });
      setPolicies((p) => ({ ...p, [editing.id]: saved ?? next }));
      toast({ title: t("rateLimits.saved", "The limit of {{domain}} is saved.", { domain: editing.fqdn }) });
      setEditing(null);
    } catch (err: any) {
      toast({ title: err?.details?.detail || err?.message || t("rateLimits.failed", "The limit could not be saved."), variant: "destructive" });
    } finally {
      setSaving(false);
    }
  };

  return (
    <div className="space-y-4" data-testid="rate-limits-page">
      <div className="flex flex-wrap items-start justify-between gap-3">
        <div>
          <h2 className="text-lg font-semibold">{t("rateLimits.title", "Rate limiting")}</h2>
          <p className="text-sm text-muted-foreground">
            {t("rateLimits.subtitle", "Requests per second one visitor may make to a domain; above it the visitor gets HTTP 429.")}
          </p>
        </div>
        <Button variant="outline" size="sm" onClick={() => void load()}>
          <RefreshCw className="mr-1.5 h-3.5 w-3.5" />
          {t("common.refresh", "Refresh")}
        </Button>
      </div>

      <div className="relative max-w-xs">
        <Search className="pointer-events-none absolute left-3 top-2.5 h-4 w-4 text-muted-foreground" />
        <Input
          value={query}
          onChange={(e) => setQuery(e.target.value)}
          placeholder={t("rateLimits.search", "Search domains or users")}
          aria-label={t("rateLimits.search", "Search domains or users")}
          className="pl-9"
        />
      </div>

      <div className="overflow-x-auto rounded-lg border bg-card">
        <table className="w-full text-sm">
          <thead className="border-b bg-muted/40 text-left text-xs uppercase text-muted-foreground">
            <tr>
              <th className="px-4 py-2.5">{t("rateLimits.domain", "Domain")}</th>
              <th className="px-4 py-2.5">{t("rateLimits.user", "User")}</th>
              <th className="px-4 py-2.5">{t("rateLimits.setting", "Limit")}</th>
              <th className="px-4 py-2.5 text-right">{t("common.actions", "Actions")}</th>
            </tr>
          </thead>
          <tbody>
            {!domains ? (
              <tr>
                <td colSpan={4} className="px-4 py-8 text-center text-muted-foreground">
                  {error ?? t("common.loading", "Loading...")}
                </td>
              </tr>
            ) : shown.length === 0 ? (
              <tr>
                <td colSpan={4} className="px-4 py-8 text-center text-muted-foreground">
                  {t("rateLimits.none", "No domain matches.")}
                </td>
              </tr>
            ) : (
              shown.map((d) => {
                const rate = policies[d.id]?.rate_limit_per_second;
                return (
                  <tr key={d.id} className="border-b last:border-0" data-testid={`rate-${d.fqdn}`}>
                    <td className="px-4 py-2.5 font-medium">{d.unicode || d.fqdn}</td>
                    <td className="px-4 py-2.5 text-muted-foreground">{d.tenant_username ?? "—"}</td>
                    <td className="px-4 py-2.5">
                      {rate ? (
                        <Badge variant="secondary">{t("rateLimits.perSecond", "{{n}} / s per visitor", { n: rate })}</Badge>
                      ) : (
                        <Badge variant="outline" className="text-amber-600 border-amber-300">
                          {t("rateLimits.off", "Off")}
                        </Badge>
                      )}
                    </td>
                    <td className="px-4 py-2.5 text-right">
                      <Button size="sm" variant="ghost" onClick={() => open(d)} data-testid={`rate-edit-${d.fqdn}`}>
                        {t("common.edit", "Edit")}
                      </Button>
                    </td>
                  </tr>
                );
              })
            )}
          </tbody>
        </table>
      </div>

      <Dialog open={editing !== null} onOpenChange={(o) => !o && setEditing(null)}>
        <DialogContent onClose={() => setEditing(null)} className="max-w-md">
          <DialogHeader>
            <div className="flex items-center gap-2 text-primary">
              <Gauge className="h-5 w-5" />
              <DialogTitle>{editing?.fqdn}</DialogTitle>
            </div>
            <DialogDescription>
              {t("rateLimits.dialog", "Requests per second one visitor may make (1 to 1000). Leave it empty for no limit.")}
            </DialogDescription>
          </DialogHeader>
          <div className="space-y-3">
            <label className="block space-y-1 text-sm">
              <span className="font-medium">{t("rateLimits.limit", "Requests per second")}</span>
              <Input
                type="number"
                min={1}
                max={1000}
                value={limit}
                onChange={(e) => setLimit(e.target.value)}
                placeholder={t("rateLimits.noLimit", "No limit")}
                data-testid="rate-input"
              />
            </label>
            <label className="block space-y-1 text-sm">
              <span className="font-medium">{t("rateLimits.password", "Your password")}</span>
              <Input
                type="password"
                autoComplete="current-password"
                value={password}
                onChange={(e) => setPassword(e.target.value)}
                data-testid="rate-password"
              />
            </label>
          </div>
          <DialogFooter>
            <Button variant="outline" onClick={() => setEditing(null)}>
              {t("common.cancel", "Cancel")}
            </Button>
            <Button onClick={() => void save()} disabled={saving || !password} data-testid="rate-save">
              {t("common.save", "Save")}
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </div>
  );
}
