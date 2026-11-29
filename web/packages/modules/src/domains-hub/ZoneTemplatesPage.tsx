import React, { useCallback, useEffect, useState } from "react";
import { Badge, Button, Input, useToast } from "@builtpanel/ui";
import { useTranslation } from "@builtpanel/i18n";
import { apiFetch } from "@builtpanel/api";
import { FileText, Plus, Star, Trash2 } from "lucide-react";

/** One line of a zone template (`TemplateLine`). */
export interface TemplateLine {
  name: string;
  type: string;
  content: string;
  ttl?: number | null;
  priority?: number | null;
}

/** A zone template (`DnsTemplateView`). */
export interface ZoneTemplate {
  id: string;
  name: string;
  description: string;
  records: TemplateLine[];
  is_default: boolean;
  built_in: boolean;
  updated_at: string;
}

const BASE = "/api/v1/admin/dns/templates";

/** The lines as text, one record a line: `name ttl TYPE [priority] content`. */
export function linesToText(records: TemplateLine[]): string {
  return records
    .map((r) => {
      const prio = r.priority !== null && r.priority !== undefined ? ` ${r.priority}` : "";
      return `${r.name}\t${r.ttl ?? 3600}\t${r.type}${prio}\t${r.content}`;
    })
    .join("\n");
}

/** Reads the text back; lines that are empty or start with `;` are skipped. */
export function textToLines(text: string): { records: TemplateLine[]; errors: string[] } {
  const records: TemplateLine[] = [];
  const errors: string[] = [];
  text.split("\n").forEach((raw, i) => {
    const line = raw.trim();
    if (!line || line.startsWith(";")) return;
    const words = line.split(/\s+/);
    if (words.length < 4) {
      errors.push(`line ${i + 1}: write name, ttl, type and content`);
      return;
    }
    const [name, ttlText, typeText, ...rest] = words;
    const type = typeText.toUpperCase();
    const ttl = Number(ttlText);
    if (!Number.isInteger(ttl)) {
      errors.push(`line ${i + 1}: the ttl is a number of seconds`);
      return;
    }
    let priority: number | null = null;
    if ((type === "MX" || type === "SRV") && /^\d+$/.test(rest[0] ?? "")) {
      priority = Number(rest.shift());
    }
    records.push({ name, ttl, type, priority, content: rest.join(" ") });
  });
  return { records, errors };
}

/**
 * The DNS zone templates new domains start from. `{{domain}}`, `{{ipv4}}` and `{{ipv6}}` are filled
 * in for each domain. Saving asks for the password.
 */
export function ZoneTemplatesPage() {
  const { t } = useTranslation();
  const { toast } = useToast();
  const [templates, setTemplates] = useState<ZoneTemplate[] | null>(null);
  const [texts, setTexts] = useState<Record<string, string>>({});
  const [error, setError] = useState<string | null>(null);
  const [password, setPassword] = useState("");
  const [busy, setBusy] = useState<string | null>(null);
  const [newName, setNewName] = useState("");

  const load = useCallback(async () => {
    try {
      const res = await apiFetch<{ items: ZoneTemplate[] }>(BASE);
      setTemplates(res.items);
      setTexts(Object.fromEntries(res.items.map((z) => [z.id, linesToText(z.records)])));
      setError(null);
    } catch (err: any) {
      setError(err?.message || t("zoneTemplates.loadError", "The zone templates could not be loaded."));
    }
  }, [t]);

  useEffect(() => {
    void load();
  }, [load]);

  const withSudo = async (id: string, work: () => Promise<void>, done: string) => {
    if (!password) {
      toast({ title: t("zoneTemplates.needPassword", "Type your password first: changes to templates ask for it."), variant: "destructive" });
      return;
    }
    setBusy(id);
    try {
      await apiFetch("/api/v1/auth/sudo", { method: "POST", body: JSON.stringify({ password }) });
      await work();
      toast({ title: done });
      await load();
    } catch (err: any) {
      toast({ title: err?.details?.detail || err?.message || t("zoneTemplates.failed", "The change failed."), variant: "destructive" });
    } finally {
      setBusy(null);
    }
  };

  const save = (z: ZoneTemplate, makeDefault = false) => {
    const { records, errors } = textToLines(texts[z.id] ?? "");
    if (errors.length > 0) {
      toast({ title: errors.join("; "), variant: "destructive" });
      return;
    }
    void withSudo(
      z.id,
      async () => {
        await apiFetch(`${BASE}/${encodeURIComponent(z.id)}`, {
          method: "PUT",
          body: JSON.stringify({ name: z.name, description: z.description, records, is_default: makeDefault || z.is_default }),
        });
      },
      t("zoneTemplates.saved", "{{name}} is saved.", { name: z.name }),
    );
  };

  const create = () => {
    const name = newName.trim();
    if (!/^[a-z0-9_]{2,32}$/.test(name)) {
      toast({ title: t("zoneTemplates.badName", "Use 2-32 lower-case letters, digits and _."), variant: "destructive" });
      return;
    }
    const base = templates?.find((z) => z.is_default);
    void withSudo(
      "new",
      async () => {
        await apiFetch(BASE, {
          method: "POST",
          body: JSON.stringify({ name, description: "", records: base?.records ?? [], is_default: false }),
        });
        setNewName("");
      },
      t("zoneTemplates.created", "{{name}} is made from the default template.", { name }),
    );
  };

  const remove = (z: ZoneTemplate) =>
    void withSudo(
      z.id,
      async () => {
        await apiFetch(`${BASE}/${encodeURIComponent(z.id)}`, { method: "DELETE" });
      },
      t("zoneTemplates.deleted", "{{name}} is deleted.", { name: z.name }),
    );

  return (
    <div className="space-y-6" data-testid="zone-templates-page">
      <div>
        <h2 className="text-lg font-semibold">{t("zoneTemplates.title", "Zone templates")}</h2>
        <p className="text-sm text-muted-foreground">
          {t(
            "zoneTemplates.subtitle",
            "The DNS records every new domain starts with. One record a line: name, ttl, type, priority (MX and SRV) and content; {{domain}}, {{ipv4}} and {{ipv6}} are filled in. Lines starting with ; are notes.",
          )}
        </p>
      </div>

      <div className="flex flex-wrap items-end gap-3 rounded-lg border bg-card p-4">
        <label className="space-y-1 text-sm">
          <span className="font-medium">{t("zoneTemplates.password", "Your password (for saving)")}</span>
          <Input
            type="password"
            autoComplete="current-password"
            value={password}
            onChange={(e) => setPassword(e.target.value)}
            className="w-64"
            data-testid="zone-password"
          />
        </label>
        <label className="space-y-1 text-sm">
          <span className="font-medium">{t("zoneTemplates.newName", "New template")}</span>
          <Input value={newName} onChange={(e) => setNewName(e.target.value)} placeholder="web_only" className="w-48" />
        </label>
        <Button variant="outline" onClick={create} disabled={busy === "new"}>
          <Plus className="mr-1.5 h-4 w-4" />
          {t("zoneTemplates.add", "Add")}
        </Button>
      </div>

      {!templates ? (
        <p className="text-sm text-muted-foreground">{error ?? t("common.loading", "Loading...")}</p>
      ) : (
        templates.map((z) => (
          <section key={z.id} className="grid gap-4 border-b pb-6 last:border-0 lg:grid-cols-[260px_1fr]" data-testid={`zone-${z.name}`}>
            <div className="space-y-2">
              <div className="flex flex-wrap items-center gap-2">
                <h3 className="font-semibold">{z.name}</h3>
                {z.is_default && <Badge>{t("zoneTemplates.default", "Default")}</Badge>}
                {z.built_in && <Badge variant="outline">{t("zoneTemplates.builtIn", "Built in")}</Badge>}
              </div>
              {z.description && <p className="text-sm text-muted-foreground">{z.description}</p>}
            </div>
            <div className="overflow-hidden rounded-lg border bg-card">
              <div className="flex items-center justify-between border-b bg-muted/40 px-3 py-2">
                <span className="inline-flex items-center gap-1.5 font-mono text-xs text-muted-foreground">
                  <FileText className="h-3.5 w-3.5" />
                  {z.name}.zone
                </span>
                <div className="flex items-center gap-1">
                  {!z.is_default && (
                    <Button size="sm" variant="ghost" onClick={() => save(z, true)} disabled={busy === z.id}>
                      <Star className="mr-1 h-3.5 w-3.5" />
                      {t("zoneTemplates.makeDefault", "Make default")}
                    </Button>
                  )}
                  {!z.built_in && !z.is_default && (
                    <Button size="sm" variant="ghost" onClick={() => remove(z)} disabled={busy === z.id} aria-label={t("common.delete", "Delete")}>
                      <Trash2 className="h-3.5 w-3.5" />
                    </Button>
                  )}
                  <Button size="sm" onClick={() => save(z)} disabled={busy === z.id} data-testid={`zone-save-${z.name}`}>
                    {t("common.save", "Save")}
                  </Button>
                </div>
              </div>
              <textarea
                value={texts[z.id] ?? ""}
                onChange={(e) => setTexts((x) => ({ ...x, [z.id]: e.target.value }))}
                spellCheck={false}
                rows={Math.min(24, Math.max(8, (texts[z.id] ?? "").split("\n").length + 1))}
                className="block w-full resize-y bg-background p-3 font-mono text-xs leading-relaxed focus:outline-none"
                aria-label={z.name}
                data-testid={`zone-text-${z.name}`}
              />
            </div>
          </section>
        ))
      )}
    </div>
  );
}
