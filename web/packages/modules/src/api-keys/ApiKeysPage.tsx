import React, { useCallback, useEffect, useState } from "react";
import {
  Button,
  Dialog,
  DialogContent,
  DialogFooter,
  DialogHeader,
  DialogTitle,
  Input,
  useToast,
} from "@builtpanel/ui";
import { useTranslation } from "@builtpanel/i18n";
import { useSession } from "@builtpanel/auth";
import { Pencil, Plus, Trash2 } from "lucide-react";
import { Failed, Loading } from "../server-utilities/parts";
import {
  changeKey,
  createKey,
  deleteKeys,
  errorText,
  listKeys,
  listTools,
  parseIps,
  type ApiKey,
  type ApiTool,
} from "./api";
import { CopyBox, ToolPicker, formatDate, usePasswordGate } from "./parts";

/** API Keys: keys for scripts and billing systems, with an IP allowlist and the tools they may use. */
export function ApiKeysPage() {
  const { t } = useTranslation();
  const { toast } = useToast();
  const { data: session } = useSession();
  const gate = usePasswordGate();
  const [keys, setKeys] = useState<ApiKey[] | null>(null);
  const [tools, setTools] = useState<ApiTool[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [checked, setChecked] = useState<Set<string>>(new Set());
  const [editing, setEditing] = useState<ApiKey | "new" | null>(null);
  const [secret, setSecret] = useState<string | null>(null);

  const load = useCallback(async () => {
    setError(null);
    try {
      const [k, tl] = await Promise.all([listKeys("api"), listTools()]);
      setKeys(k);
      setTools(tl.tools ?? []);
    } catch (err) {
      setError(errorText(err, t("common.error")));
    }
  }, [t]);

  useEffect(() => {
    void load();
  }, [load]);

  const remove = async (ids: string[]) => {
    if (ids.length === 0 || !window.confirm(t("apiKeys.confirmDelete", { n: ids.length }))) return;
    try {
      await gate.run(() => deleteKeys(ids));
      setChecked(new Set());
      toast({ title: t("apiKeys.deleted", { n: ids.length }) });
      await load();
    } catch (err) {
      toast({ title: t("common.error"), description: errorText(err, ""), variant: "destructive" });
    }
  };

  const all = keys ?? [];
  const allChecked = all.length > 0 && all.every((k) => checked.has(k.id));
  const toggle = (id: string) => {
    const next = new Set(checked);
    if (next.has(id)) next.delete(id);
    else next.add(id);
    setChecked(next);
  };

  return (
    <div className="space-y-4" data-testid="api-keys-page">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <p className="text-sm text-muted-foreground">{t("apiKeys.keysHint")}</p>
        <div className="flex gap-2">
          <Button size="sm" className="gap-1" onClick={() => setEditing("new")} data-testid="add-key">
            <Plus className="h-4 w-4" />
            {t("apiKeys.addNew")}
          </Button>
          <Button
            size="sm"
            variant="destructive"
            className="gap-1"
            disabled={checked.size === 0}
            onClick={() => void remove([...checked])}
            data-testid="delete-selected"
          >
            <Trash2 className="h-4 w-4" />
            {t("apiKeys.deleteSelected")}
          </Button>
        </div>
      </div>

      {secret && (
        <div className="space-y-2 rounded-md border border-amber-500/40 bg-amber-500/5 p-4" data-testid="new-secret">
          <p className="text-sm font-medium">{t("apiKeys.secretOnce")}</p>
          <CopyBox text={secret} label={t("apiKeys.colKey")} />
          <Button size="sm" variant="outline" onClick={() => setSecret(null)}>
            {t("apiKeys.done")}
          </Button>
        </div>
      )}

      {error ? (
        <Failed message={error} onRetry={() => void load()} />
      ) : keys === null ? (
        <Loading />
      ) : (
        <div className="overflow-x-auto rounded-md border">
          <table className="w-full text-sm">
            <thead className="bg-muted text-left">
              <tr>
                <th className="w-8 p-2">
                  <input
                    type="checkbox"
                    aria-label={t("apiKeys.selectAll")}
                    checked={allChecked}
                    onChange={() => setChecked(allChecked ? new Set() : new Set(all.map((k) => k.id)))}
                  />
                </th>
                <th className="p-2">{t("apiKeys.colUser")}</th>
                <th className="p-2">{t("apiKeys.colKey")}</th>
                <th className="p-2">{t("apiKeys.colIps")}</th>
                <th className="p-2">{t("apiKeys.colActs")}</th>
                <th className="p-2">{t("apiKeys.colNotes")}</th>
                <th className="p-2">{t("apiKeys.colCreated")}</th>
                <th className="p-2">{t("apiKeys.colOptions")}</th>
              </tr>
            </thead>
            <tbody>
              {all.map((k) => (
                <tr key={k.id} className="border-t" data-testid="key-row">
                  <td className="p-2">
                    <input type="checkbox" aria-label={k.name} checked={checked.has(k.id)} onChange={() => toggle(k.id)} />
                  </td>
                  <td className="p-2">{session?.user?.username ?? "—"}</td>
                  <td className="p-2 font-mono text-xs">{k.prefix}…</td>
                  <td className="p-2 text-xs">{k.allowed_ips.length ? k.allowed_ips.join(", ") : t("apiKeys.anyIp")}</td>
                  <td className="p-2 text-xs">
                    {k.all_tools ? t("apiKeys.allActs") : t("apiKeys.someActs", { n: k.tools.length })}
                  </td>
                  <td className="p-2">{k.name}</td>
                  <td className="p-2 text-xs">{formatDate(k.created_at)}</td>
                  <td className="p-2">
                    <div className="flex gap-1">
                      <Button size="sm" variant="ghost" aria-label={t("apiKeys.edit")} onClick={() => setEditing(k)}>
                        <Pencil className="h-4 w-4" />
                      </Button>
                      <Button size="sm" variant="ghost" aria-label={t("apiKeys.delete")} onClick={() => void remove([k.id])}>
                        <Trash2 className="h-4 w-4 text-destructive" />
                      </Button>
                    </div>
                  </td>
                </tr>
              ))}
              {all.length === 0 && (
                <tr>
                  <td colSpan={8} className="p-6 text-center text-muted-foreground">
                    {t("apiKeys.noKeys")}
                  </td>
                </tr>
              )}
            </tbody>
          </table>
        </div>
      )}

      {editing && (
        <KeyDialog
          key={editing === "new" ? "new" : editing.id}
          editing={editing === "new" ? null : editing}
          tools={tools}
          onClose={() => setEditing(null)}
          onSave={async (form) => {
            if (editing === "new") {
              const made = await gate.run(() =>
                createKey({
                  kind: "api",
                  name: form.name,
                  all_tools: form.allTools,
                  tools: form.allTools ? [] : [...form.tools],
                  allowed_ips: form.ips,
                  expires_in_days: form.days,
                }),
              );
              setSecret(made.secret);
            } else {
              await gate.run(() =>
                changeKey(editing.id, {
                  name: form.name,
                  all_tools: form.allTools,
                  tools: form.allTools ? [] : [...form.tools],
                  allowed_ips: form.ips,
                }),
              );
              toast({ title: t("apiKeys.saved") });
            }
            setEditing(null);
            await load();
          }}
        />
      )}
      {gate.dialog}
    </div>
  );
}

interface KeyForm {
  name: string;
  ips: string[];
  allTools: boolean;
  tools: Set<string>;
  days: number | null;
}

function KeyDialog({
  editing,
  tools,
  onClose,
  onSave,
}: {
  editing: ApiKey | null;
  tools: ApiTool[];
  onClose: () => void;
  onSave: (form: KeyForm) => Promise<void>;
}) {
  const { t } = useTranslation();
  const [name, setName] = useState(editing?.name ?? "");
  const [ips, setIps] = useState(editing?.allowed_ips.join("\n") ?? "");
  const [allTools, setAllTools] = useState(editing?.all_tools ?? true);
  const [picked, setPicked] = useState<Set<string>>(new Set(editing?.tools ?? []));
  const [days, setDays] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const submit = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!name.trim()) return;
    if (!allTools && picked.size === 0) {
      setError(t("apiKeys.pickTools"));
      return;
    }
    setBusy(true);
    setError(null);
    try {
      const n = Number.parseInt(days, 10);
      await onSave({
        name: name.trim(),
        ips: parseIps(ips),
        allTools,
        tools: picked,
        days: Number.isFinite(n) && n > 0 ? n : null,
      });
    } catch (err) {
      setError(errorText(err, t("common.error")));
    } finally {
      setBusy(false);
    }
  };

  return (
    <Dialog open onOpenChange={(o) => !o && onClose()}>
      <DialogContent onClose={onClose} className="max-h-[90vh] overflow-y-auto" data-testid="key-dialog">
        <form onSubmit={submit} className="space-y-4">
          <DialogHeader>
            <DialogTitle>{editing ? t("apiKeys.editTitle") : t("apiKeys.addTitle")}</DialogTitle>
          </DialogHeader>
          <label className="block space-y-1 text-sm">
            <span className="font-medium">{t("apiKeys.colNotes")}</span>
            <Input value={name} maxLength={200} onChange={(e) => setName(e.target.value)} aria-label={t("apiKeys.colNotes")} />
          </label>
          <label className="block space-y-1 text-sm">
            <span className="font-medium">{t("apiKeys.colIps")}</span>
            <textarea
              className="w-full rounded-md border bg-background p-2 font-mono text-xs"
              rows={3}
              value={ips}
              placeholder="203.0.113.5&#10;2001:db8::/32"
              onChange={(e) => setIps(e.target.value)}
              aria-label={t("apiKeys.colIps")}
            />
            <span className="text-xs text-muted-foreground">{t("apiKeys.ipsHint")}</span>
          </label>
          {!editing && (
            <label className="block space-y-1 text-sm">
              <span className="font-medium">{t("apiKeys.expiresDays")}</span>
              <Input
                type="number"
                min={1}
                value={days}
                onChange={(e) => setDays(e.target.value)}
                placeholder={t("apiKeys.never")}
                aria-label={t("apiKeys.expiresDays")}
              />
            </label>
          )}
          <label className="flex items-center gap-2 text-sm">
            <input type="checkbox" checked={allTools} onChange={(e) => setAllTools(e.target.checked)} />
            {t("apiKeys.allToolsLabel")}
          </label>
          {!allTools && <ToolPicker tools={tools} selected={picked} onChange={setPicked} />}
          {error && <p className="text-sm text-destructive" role="alert">{error}</p>}
          <DialogFooter>
            <Button type="button" variant="outline" onClick={onClose}>
              {t("common.cancel")}
            </Button>
            <Button type="submit" disabled={busy || !name.trim()} data-testid="save-key">
              {editing ? t("apiKeys.save") : t("apiKeys.create")}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
}
