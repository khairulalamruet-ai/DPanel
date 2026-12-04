import React, { useMemo, useRef, useState } from "react";
import { Button, Dialog, DialogContent, DialogFooter, DialogHeader, DialogTitle, Input } from "@builtpanel/ui";
import { useTranslation } from "@builtpanel/i18n";
import { Check, Copy, Search } from "lucide-react";
import { confirmPassword, errorText, needsPassword, type ApiTool } from "./api";

/**
 * Runs an action that may need the password again: when the server answers
 * `reauth_required`, a dialog asks for it and the action runs once more.
 */
export function usePasswordGate() {
  const { t } = useTranslation();
  const [open, setOpen] = useState(false);
  const [password, setPassword] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const waiting = useRef<{ run: () => Promise<unknown>; done: (v: unknown) => void; fail: (e: unknown) => void } | null>(
    null,
  );

  async function run<T>(action: () => Promise<T>): Promise<T> {
    try {
      return await action();
    } catch (err) {
      if (!needsPassword(err)) throw err;
      setPassword("");
      setError(null);
      setOpen(true);
      return new Promise<T>((done, fail) => {
        waiting.current = { run: action, done: done as (v: unknown) => void, fail };
      });
    }
  }

  const close = () => {
    setOpen(false);
    waiting.current?.fail(new Error(t("apiKeys.passwordCancelled")));
    waiting.current = null;
  };

  const submit = async (e?: React.FormEvent) => {
    e?.preventDefault();
    if (!password || !waiting.current) return;
    setBusy(true);
    setError(null);
    try {
      await confirmPassword(password);
      const pending = waiting.current;
      waiting.current = null;
      setOpen(false);
      pending.run().then(pending.done, pending.fail);
    } catch (err) {
      setError(errorText(err, t("common.error")));
    } finally {
      setBusy(false);
    }
  };

  const dialog = (
    <Dialog open={open} onOpenChange={(o) => !o && close()}>
      <DialogContent onClose={close} data-testid="password-dialog">
        <form onSubmit={submit} className="space-y-4">
          <DialogHeader>
            <DialogTitle>{t("apiKeys.passwordTitle")}</DialogTitle>
          </DialogHeader>
          <p className="text-sm text-muted-foreground">{t("apiKeys.passwordHint")}</p>
          <Input
            type="password"
            autoFocus
            autoComplete="current-password"
            aria-label={t("apiKeys.password")}
            value={password}
            onChange={(e) => setPassword(e.target.value)}
          />
          {error && <p className="text-sm text-destructive" role="alert">{error}</p>}
          <DialogFooter>
            <Button type="button" variant="outline" onClick={close}>
              {t("common.cancel")}
            </Button>
            <Button type="submit" disabled={busy || !password}>
              {t("apiKeys.confirm")}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );

  return { run, dialog };
}

/** A text with a Copy button. */
export function CopyBox({ text, label, multiline }: { text: string; label: string; multiline?: boolean }) {
  const { t } = useTranslation();
  const [copied, setCopied] = useState(false);
  const copy = () => {
    void navigator.clipboard?.writeText(text);
    setCopied(true);
    setTimeout(() => setCopied(false), 1500);
  };
  return (
    <div className="flex items-start gap-2">
      {multiline ? (
        <pre className="flex-1 overflow-x-auto rounded-md border bg-muted/40 p-3 text-xs" aria-label={label}>
          {text}
        </pre>
      ) : (
        <Input readOnly value={text} aria-label={label} className="flex-1 font-mono text-xs" />
      )}
      <Button type="button" variant="outline" size="sm" onClick={copy} className="gap-1">
        {copied ? <Check className="h-4 w-4" /> : <Copy className="h-4 w-4" />}
        {copied ? t("apiKeys.copied") : t("apiKeys.copy")}
      </Button>
    </div>
  );
}

/** The table of tools a key can use, with search, Select all and Clear all. */
export function ToolPicker({
  tools,
  selected,
  onChange,
}: {
  tools: ApiTool[];
  selected: Set<string>;
  onChange: (next: Set<string>) => void;
}) {
  const { t } = useTranslation();
  const [query, setQuery] = useState("");
  const shown = useMemo(() => {
    const q = query.trim().toLowerCase();
    if (!q) return tools;
    return tools.filter((tool) =>
      [tool.name, tool.category, tool.description, tool.path].some((s) => s.toLowerCase().includes(q)),
    );
  }, [tools, query]);

  const toggle = (name: string) => {
    const next = new Set(selected);
    if (next.has(name)) next.delete(name);
    else next.add(name);
    onChange(next);
  };
  const selectAll = () => onChange(new Set([...selected, ...shown.map((x) => x.name)]));
  const clearAll = () => {
    const next = new Set(selected);
    shown.forEach((x) => next.delete(x.name));
    onChange(next);
  };

  return (
    <div className="space-y-2" data-testid="tool-picker">
      <div className="flex flex-wrap items-center gap-2">
        <div className="relative flex-1 min-w-[12rem]">
          <Search className="absolute left-2 top-2.5 h-4 w-4 text-muted-foreground" />
          <Input
            className="pl-8"
            placeholder={t("apiKeys.searchTools")}
            aria-label={t("apiKeys.searchTools")}
            value={query}
            onChange={(e) => setQuery(e.target.value)}
          />
        </div>
        <Button type="button" variant="outline" size="sm" onClick={selectAll}>
          {t("apiKeys.selectAll")}
        </Button>
        <Button type="button" variant="outline" size="sm" onClick={clearAll}>
          {t("apiKeys.clearAll")}
        </Button>
        <span className="text-sm text-muted-foreground" data-testid="tool-count">
          {t("apiKeys.selectedCount", { n: selected.size, total: tools.length })}
        </span>
      </div>
      <div className="max-h-80 overflow-y-auto rounded-md border">
        <table className="w-full text-sm">
          <thead className="sticky top-0 bg-muted text-left">
            <tr>
              <th className="w-8 p-2" />
              <th className="p-2">{t("apiKeys.colTool")}</th>
              <th className="p-2">{t("apiKeys.colAct")}</th>
              <th className="p-2">{t("apiKeys.colCategory")}</th>
              <th className="p-2">{t("apiKeys.colDescription")}</th>
            </tr>
          </thead>
          <tbody>
            {shown.map((tool) => (
              <tr key={tool.name} className="border-t hover:bg-muted/40">
                <td className="p-2">
                  <input
                    type="checkbox"
                    aria-label={tool.name}
                    checked={selected.has(tool.name)}
                    onChange={() => toggle(tool.name)}
                  />
                </td>
                <td className="p-2 font-mono text-xs">{tool.name}</td>
                <td className="p-2 text-xs">
                  <span className={tool.changes ? "text-amber-600" : "text-muted-foreground"}>{tool.method}</span>{" "}
                  <span className="font-mono">{tool.path}</span>
                </td>
                <td className="p-2">{tool.category}</td>
                <td className="p-2 text-muted-foreground">{tool.description}</td>
              </tr>
            ))}
            {shown.length === 0 && (
              <tr>
                <td colSpan={5} className="p-4 text-center text-muted-foreground">
                  {t("apiKeys.noTools")}
                </td>
              </tr>
            )}
          </tbody>
        </table>
      </div>
    </div>
  );
}

export function formatDate(iso?: string | null): string {
  if (!iso) return "—";
  const d = new Date(iso);
  return Number.isNaN(d.getTime()) ? iso : d.toLocaleString();
}
