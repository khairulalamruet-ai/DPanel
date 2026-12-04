import React, { useCallback, useEffect, useState } from "react";
import { Button, Input, useToast } from "@builtpanel/ui";
import { useTranslation } from "@builtpanel/i18n";
import { useSession } from "@builtpanel/auth";
import { KeyRound, Settings2, ShieldCheck, ShieldOff, Trash2 } from "lucide-react";
import { Failed, Loading, Panel } from "../server-utilities/parts";
import {
  clientConfig,
  createKey,
  deleteKeys,
  errorText,
  listKeys,
  listTools,
  mcpEndpoint,
  setMcpEnabled,
  type ApiKey,
  type ApiTools,
} from "./api";
import { CopyBox, ToolPicker, formatDate, usePasswordGate } from "./parts";

type Client = "claude" | "cursor" | "cli";
const CLIENTS: Client[] = ["claude", "cursor", "cli"];

/** MCP Configuration: the server switch, new MCP keys with chosen tools, and client settings. */
export function McpPage() {
  const { t } = useTranslation();
  const { toast } = useToast();
  const { hasPermission } = useSession();
  const gate = usePasswordGate();
  const [info, setInfo] = useState<ApiTools | null>(null);
  const [keys, setKeys] = useState<ApiKey[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [disable, setDisable] = useState(false);
  const [picked, setPicked] = useState<Set<string>>(new Set());
  const [name, setName] = useState("");
  const [made, setMade] = useState<{ id: string; secret: string } | null>(null);
  const [configFor, setConfigFor] = useState<string | null>(null);
  const [client, setClient] = useState<Client>("claude");
  const [busy, setBusy] = useState(false);
  const canSwitch = hasPermission("admin.settings.manage");

  const load = useCallback(async () => {
    setError(null);
    try {
      const [tools, k] = await Promise.all([listTools(), listKeys("mcp")]);
      setInfo(tools);
      setDisable(!tools.mcp_enabled);
      setKeys(k);
    } catch (err) {
      setError(errorText(err, t("common.error")));
    }
  }, [t]);

  useEffect(() => {
    void load();
  }, [load]);

  if (error) return <Failed message={error} onRetry={() => void load()} />;
  if (!info) return <Loading />;

  const url = mcpEndpoint(info.mcp_path);

  const saveSwitch = async () => {
    setBusy(true);
    try {
      await gate.run(() => setMcpEnabled(!disable));
      toast({ title: t("apiKeys.saved") });
      await load();
    } catch (err) {
      toast({ title: t("common.error"), description: errorText(err, ""), variant: "destructive" });
    } finally {
      setBusy(false);
    }
  };

  const generate = async () => {
    if (picked.size === 0) {
      toast({ title: t("apiKeys.pickTools"), variant: "destructive" });
      return;
    }
    setBusy(true);
    try {
      const res = await gate.run(() =>
        createKey({
          kind: "mcp",
          name: name.trim() || t("apiKeys.mcpDefaultName"),
          all_tools: picked.size === info.tools.length,
          tools: [...picked],
          allowed_ips: [],
          expires_in_days: null,
        }),
      );
      setMade({ id: res.key.id, secret: res.secret });
      setConfigFor(res.key.id);
      setName("");
      setKeys(await listKeys("mcp"));
    } catch (err) {
      toast({ title: t("common.error"), description: errorText(err, ""), variant: "destructive" });
    } finally {
      setBusy(false);
    }
  };

  const remove = async (id: string) => {
    if (!window.confirm(t("apiKeys.confirmDelete", { n: 1 }))) return;
    try {
      await gate.run(() => deleteKeys([id]));
      if (configFor === id) setConfigFor(null);
      if (made?.id === id) setMade(null);
      setKeys(await listKeys("mcp"));
    } catch (err) {
      toast({ title: t("common.error"), description: errorText(err, ""), variant: "destructive" });
    }
  };

  return (
    <div className="space-y-4" data-testid="mcp-page">
      <div
        className={`flex items-center gap-2 rounded-md border p-3 text-sm ${
          info.mcp_enabled ? "border-emerald-500/40 bg-emerald-500/5" : "border-destructive/40 bg-destructive/5"
        }`}
        role="status"
        data-testid="mcp-status"
      >
        {info.mcp_enabled ? <ShieldCheck className="h-4 w-4 text-emerald-600" /> : <ShieldOff className="h-4 w-4 text-destructive" />}
        {info.mcp_enabled ? t("apiKeys.mcpOn") : t("apiKeys.mcpOff")}
      </div>

      {canSwitch && (
        <Panel title={t("apiKeys.mcpServer")} testId="mcp-switch">
          <div className="flex flex-wrap items-center gap-3">
            <label className="flex items-center gap-2 text-sm">
              <input type="checkbox" checked={disable} onChange={(e) => setDisable(e.target.checked)} />
              {t("apiKeys.disableGlobally")}
            </label>
            <Button size="sm" onClick={() => void saveSwitch()} disabled={busy || disable === !info.mcp_enabled}>
              {t("apiKeys.save")}
            </Button>
          </div>
        </Panel>
      )}

      <Panel title={t("apiKeys.generateTitle")} testId="mcp-generate">
        <div className="space-y-4">
          <div className="space-y-1">
            <p className="text-sm font-medium">{t("apiKeys.endpoint")}</p>
            <CopyBox text={url} label={t("apiKeys.endpoint")} />
          </div>
          <ToolPicker tools={info.tools} selected={picked} onChange={setPicked} />
          <div className="flex flex-wrap items-center gap-2">
            <Input
              className="max-w-xs"
              placeholder={t("apiKeys.keyName")}
              aria-label={t("apiKeys.keyName")}
              value={name}
              maxLength={200}
              onChange={(e) => setName(e.target.value)}
            />
            <Button
              className="gap-1"
              onClick={() => void generate()}
              disabled={busy || picked.size === 0 || !info.mcp_enabled}
              data-testid="generate-key"
            >
              <KeyRound className="h-4 w-4" />
              {t("apiKeys.generate")}
            </Button>
          </div>
        </div>
      </Panel>

      <Panel title={t("apiKeys.yourKeys", { n: keys.length })} testId="mcp-keys">
        {keys.length === 0 ? (
          <p className="text-sm text-muted-foreground">{t("apiKeys.noKeys")}</p>
        ) : (
          <ul className="divide-y">
            {keys.map((k) => (
              <li key={k.id} className="space-y-3 py-3" data-testid="mcp-key">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <div className="text-sm">
                    <span className="font-medium">{k.name}</span>{" "}
                    <span className="font-mono text-xs text-muted-foreground">{k.prefix}…</span>
                    <div className="text-xs text-muted-foreground">
                      {k.all_tools ? t("apiKeys.allActs") : t("apiKeys.someActs", { n: k.tools.length })} ·{" "}
                      {t("apiKeys.colCreated")}: {formatDate(k.created_at)} · {t("apiKeys.lastUsed")}:{" "}
                      {formatDate(k.last_used_at)}
                    </div>
                  </div>
                  <div className="flex gap-1">
                    <Button
                      size="sm"
                      variant="outline"
                      className="gap-1"
                      onClick={() => setConfigFor(configFor === k.id ? null : k.id)}
                    >
                      <Settings2 className="h-4 w-4" />
                      {t("apiKeys.config")}
                    </Button>
                    <Button size="sm" variant="ghost" aria-label={t("apiKeys.delete")} onClick={() => void remove(k.id)}>
                      <Trash2 className="h-4 w-4 text-destructive" />
                    </Button>
                  </div>
                </div>
                {configFor === k.id && (
                  <div className="space-y-2" data-testid="mcp-config">
                    {made?.id === k.id ? (
                      <p className="text-sm font-medium text-amber-700">{t("apiKeys.secretOnce")}</p>
                    ) : (
                      <p className="text-xs text-muted-foreground">{t("apiKeys.configPlaceholder")}</p>
                    )}
                    <div className="flex gap-1" role="tablist">
                      {CLIENTS.map((c) => (
                        <Button
                          key={c}
                          size="sm"
                          role="tab"
                          aria-selected={client === c}
                          variant={client === c ? "default" : "outline"}
                          onClick={() => setClient(c)}
                        >
                          {t(`apiKeys.client.${c}`)}
                        </Button>
                      ))}
                    </div>
                    <CopyBox multiline text={clientConfig(client, url, made?.id === k.id ? made.secret : undefined)} label={t("apiKeys.config")} />
                  </div>
                )}
              </li>
            ))}
          </ul>
        )}
      </Panel>
      {gate.dialog}
    </div>
  );
}
