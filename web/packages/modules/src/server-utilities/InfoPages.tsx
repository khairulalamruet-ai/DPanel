import React, { useCallback, useEffect, useState } from "react";
import { Badge, Button, Card, CardContent, Table, TableBody, TableCell, TableHead, TableHeader, TableRow, useToast } from "@builtpanel/ui";
import { Bell, CheckCircle2, ExternalLink, Mail, Newspaper, RefreshCw } from "lucide-react";
import { useTranslation } from "@builtpanel/i18n";
import {
  dismissNotice,
  loadMailPreferences,
  loadNews,
  loadNotices,
  saveMailPreferences,
  type MailPreference,
  type NewsItem,
  type Notice,
} from "./api";
import { Failed, Loading, Panel, UtilityHeader } from "./parts";

/** Where a notice's problem is dealt with. */
const fixAt: Record<string, string> = {
  node_offline: "/nodes",
  node_draining: "/nodes",
  disk_high: "/admin/server-utilities/disk",
  memory_high: "/admin/server-utilities/ram",
  service_down: "/services",
  bandwidth_alert: "/admin/server-utilities/bandwidth",
  bandwidth_over: "/admin/server-utilities/bandwidth",
  update_available: "/update",
  smtp_missing: "/admin/notifications",
};

function severityVariant(s: Notice["severity"]): "destructive" | "secondary" | "outline" {
  return s === "critical" ? "destructive" : s === "warning" ? "secondary" : "outline";
}

export function NoticesPage() {
  const { t } = useTranslation();
  const { toast } = useToast();
  const [data, setData] = useState<{ items: Notice[]; dismissed: number } | null>(null);
  const [error, setError] = useState<string | null>(null);
  const load = useCallback(async () => {
    setError(null);
    try {
      setData(await loadNotices());
    } catch (err) {
      setError((err as Error).message);
    }
  }, []);
  useEffect(() => {
    void load();
  }, [load]);

  const text = (n: Notice) =>
    t(`serverUtilities.notices.kinds.${n.kind}`, {
      node: n.node_name ?? "",
      value: n.value ?? "",
      detail: n.detail ?? "",
      defaultValue: n.text,
    });

  return (
    <div className="space-y-6">
      <UtilityHeader icon={<Bell className="h-5 w-5" />} title={t("serverUtilities.notices.title")}>
        <Button variant="outline" size="sm" onClick={() => void load()}>
          <RefreshCw className="mr-1.5 h-4 w-4" />
          {t("serverUtilities.refresh")}
        </Button>
      </UtilityHeader>
      {error && <Failed message={error} onRetry={() => void load()} />}
      {!data && !error && <Loading />}
      {data && data.items.length === 0 && (
        <Card>
          <CardContent className="flex flex-col items-center gap-2 py-10 text-center">
            <CheckCircle2 className="h-8 w-8 text-emerald-500" />
            <p className="font-medium">{t("serverUtilities.notices.none")}</p>
          </CardContent>
        </Card>
      )}
      {data && data.items.length > 0 && (
        <div className="space-y-3" data-testid="su-notices">
          {data.items.map((n) => (
            <Card key={n.key}>
              <CardContent className="flex flex-col gap-3 p-4 sm:flex-row sm:items-center sm:justify-between">
                <div className="flex items-start gap-3">
                  <Badge variant={severityVariant(n.severity)}>{t(`serverUtilities.notices.severity.${n.severity}`)}</Badge>
                  <p className="text-sm">{text(n)}</p>
                </div>
                <div className="flex shrink-0 gap-2">
                  {fixAt[n.kind] && (
                    <Button variant="outline" size="sm" onClick={() => (window.location.href = fixAt[n.kind])}>
                      {t("serverUtilities.notices.open")}
                    </Button>
                  )}
                  <Button
                    variant="ghost"
                    size="sm"
                    onClick={() =>
                      dismissNotice(n.key, 7)
                        .then(load)
                        .catch((err: Error) =>
                          toast({ title: t("common.error"), description: err.message, variant: "destructive" }),
                        )
                    }
                  >
                    {t("serverUtilities.notices.dismiss")}
                  </Button>
                </div>
              </CardContent>
            </Card>
          ))}
        </div>
      )}
      {data && data.dismissed > 0 && (
        <p className="text-center text-xs text-muted-foreground">
          {t("serverUtilities.notices.hidden", { count: data.dismissed })}
        </p>
      )}
    </div>
  );
}

export function NewsPage() {
  const { t } = useTranslation();
  const [data, setData] = useState<{ items: NewsItem[]; current_version: string } | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const load = useCallback(async (refresh = false) => {
    setError(null);
    setLoading(true);
    try {
      setData(await loadNews(refresh));
    } catch (err) {
      setError((err as Error).message);
    } finally {
      setLoading(false);
    }
  }, []);
  useEffect(() => {
    void load();
  }, [load]);
  return (
    <div className="space-y-6">
      <UtilityHeader
        icon={<Newspaper className="h-5 w-5" />}
        title={t("serverUtilities.news.title")}
        subtitle={data ? t("serverUtilities.news.running", { version: data.current_version }) : undefined}
      >
        <Button variant="outline" size="sm" onClick={() => void load(true)} disabled={loading}>
          <RefreshCw className={`mr-1.5 h-4 w-4 ${loading ? "animate-spin" : ""}`} />
          {t("serverUtilities.refresh")}
        </Button>
      </UtilityHeader>
      {error && <Failed message={error} onRetry={() => void load(true)} />}
      {!data && !error && <Loading />}
      {data?.items.map((n) => (
        <Panel key={n.version} title={n.title}>
          <div className="mb-3 flex flex-wrap items-center gap-2 text-xs text-muted-foreground">
            <Badge variant="outline">v{n.version}</Badge>
            {n.installed && <Badge>{t("serverUtilities.news.installed")}</Badge>}
            {n.published_at && <span>{new Date(n.published_at).toLocaleDateString()}</span>}
            <a href={n.url} target="_blank" rel="noreferrer noopener" className="inline-flex items-center gap-1 underline">
              {t("serverUtilities.news.release")} <ExternalLink className="h-3 w-3" />
            </a>
          </div>
          {/* Release notes are Markdown; shown as plain text (no HTML is ever rendered from them). */}
          <pre className="max-h-80 overflow-auto whitespace-pre-wrap break-words font-sans text-sm">{n.notes || "—"}</pre>
        </Panel>
      ))}
    </div>
  );
}

export function MailPreferencesPage() {
  const { t } = useTranslation();
  const { toast } = useToast();
  const [items, setItems] = useState<MailPreference[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  const load = useCallback(async () => {
    setError(null);
    try {
      setItems((await loadMailPreferences()).items);
    } catch (err) {
      setError((err as Error).message);
    }
  }, []);
  useEffect(() => {
    void load();
  }, [load]);
  const toggle = (event: string, key: "to_clients" | "to_admins") =>
    setItems((list) => list && list.map((p) => (p.event_type === event ? { ...p, [key]: !p[key] } : p)));
  return (
    <div className="space-y-6">
      <UtilityHeader
        icon={<Mail className="h-5 w-5" />}
        title={t("serverUtilities.mail.title")}
        subtitle={t("serverUtilities.mail.subtitle")}
      >
        <Button
          disabled={!items || saving}
          onClick={async () => {
            if (!items) return;
            setSaving(true);
            try {
              await saveMailPreferences(items);
              toast({ title: t("common.success"), description: t("serverUtilities.mail.saved") });
            } catch (err) {
              toast({ title: t("common.error"), description: (err as Error).message, variant: "destructive" });
            } finally {
              setSaving(false);
            }
          }}
          data-testid="su-mail-save"
        >
          {t("serverUtilities.save")}
        </Button>
      </UtilityHeader>
      {error && <Failed message={error} onRetry={() => void load()} />}
      {!items && !error && <Loading />}
      {items && (
        <Panel title={t("serverUtilities.mail.events")}>
          <div className="overflow-x-auto">
            <Table data-testid="su-mail-table">
              <TableHeader>
                <TableRow>
                  <TableHead>{t("serverUtilities.mail.event")}</TableHead>
                  <TableHead className="text-center">{t("serverUtilities.mail.toClients")}</TableHead>
                  <TableHead className="text-center">{t("serverUtilities.mail.toAdmins")}</TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {items.map((p) => (
                  <TableRow key={p.event_type}>
                    <TableCell>
                      <p className="font-medium">
                        {t(`serverUtilities.mail.events_.${p.event_type}`, { defaultValue: p.event_type })}
                      </p>
                      <p className="font-mono text-xs text-muted-foreground">{p.event_type}</p>
                    </TableCell>
                    {(["to_clients", "to_admins"] as const).map((key) => {
                      const possible = key === "to_clients" ? p.for_clients : p.for_admins;
                      return (
                        <TableCell key={key} className="text-center">
                          {possible ? (
                            <input
                              type="checkbox"
                              aria-label={`${p.event_type} ${key}`}
                              checked={p[key]}
                              onChange={() => toggle(p.event_type, key)}
                              className="h-4 w-4"
                            />
                          ) : (
                            <span className="text-muted-foreground">—</span>
                          )}
                        </TableCell>
                      );
                    })}
                  </TableRow>
                ))}
              </TableBody>
            </Table>
          </div>
          <p className="mt-4 text-xs text-muted-foreground">{t("serverUtilities.mail.note")}</p>
        </Panel>
      )}
    </div>
  );
}
