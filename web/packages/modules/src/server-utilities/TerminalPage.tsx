import React, { useEffect, useRef, useState } from "react";
import { Button, Input, useToast } from "@builtpanel/ui";
import { useSession } from "@builtpanel/auth";
import { KeyRound, Plug, PlugZap, ShieldCheck, SquareTerminal } from "lucide-react";
import { useTranslation } from "@builtpanel/i18n";
import { sudo } from "../server-tools/api";
import { terminalHostKey, terminalUrl } from "./api";
import { Failed, NoNodes, NodePicker, Panel, UtilityHeader, useNodes } from "./parts";

type Stage = "login" | "confirm" | "open" | "closed";

/**
 * The node's own SSH shell in the browser. The panel never runs a shell: it logs in to the node's SSH
 * server with the login typed here (used for this one connection) after the administrator confirmed the
 * server's host key, and carries the bytes over a WebSocket.
 */
export function TerminalPage() {
  const { t } = useTranslation();
  const { toast } = useToast();
  const { hasPermission } = useSession();
  const canManage = hasPermission("admin.server.manage");
  const { nodes, nodeId, setNodeId, loading: nodesLoading, error: nodesError } = useNodes();
  const [stage, setStage] = useState<Stage>("login");
  const [panelPassword, setPanelPassword] = useState("");
  const [target, setTarget] = useState<{ host: string; port: number; host_key_sha256: string } | null>(null);
  const [user, setUser] = useState("root");
  const [sshPassword, setSshPassword] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const screen = useRef<HTMLDivElement>(null);
  const socket = useRef<WebSocket | null>(null);
  const cleanup = useRef<() => void>(() => {});

  useEffect(() => () => cleanup.current(), []);
  useEffect(() => {
    cleanup.current();
    setStage("login");
    setTarget(null);
  }, [nodeId]);

  const lookUp = async () => {
    setBusy(true);
    setError(null);
    try {
      await sudo(panelPassword);
      setPanelPassword("");
      setTarget(await terminalHostKey(nodeId));
      setStage("confirm");
    } catch (err) {
      setError((err as Error).message);
    } finally {
      setBusy(false);
    }
  };

  const connect = async () => {
    if (!target || !screen.current) return;
    setBusy(true);
    setError(null);
    const [{ Terminal }, { FitAddon }] = await Promise.all([import("@xterm/xterm"), import("@xterm/addon-fit")]);
    await import("@xterm/xterm/css/xterm.css");
    const term = new Terminal({ cursorBlink: true, fontSize: 14, convertEol: false });
    const fit = new FitAddon();
    term.loadAddon(fit);
    screen.current.innerHTML = "";
    term.open(screen.current);
    fit.fit();
    const ws = new WebSocket(terminalUrl(nodeId));
    ws.binaryType = "arraybuffer";
    socket.current = ws;
    const encoder = new TextEncoder();
    const onResize = () => {
      fit.fit();
      if (ws.readyState === WebSocket.OPEN) ws.send(JSON.stringify({ type: "resize", cols: term.cols, rows: term.rows }));
    };
    let ready = false;
    ws.onopen = () => {
      ws.send(
        JSON.stringify({
          user,
          password: sshPassword,
          host_key_sha256: target.host_key_sha256,
          cols: term.cols,
          rows: term.rows,
        }),
      );
      setSshPassword("");
    };
    ws.onmessage = (ev) => {
      if (typeof ev.data === "string") {
        const msg = JSON.parse(ev.data) as { type: string; message?: string };
        if (msg.type === "ready") {
          ready = true;
          onResize();
          setBusy(false);
          setStage("open");
          term.focus();
        } else if (msg.type === "error") {
          setError(msg.message ?? t("serverUtilities.terminal.failed"));
        }
        return;
      }
      term.write(new Uint8Array(ev.data as ArrayBuffer));
    };
    ws.onclose = () => {
      setBusy(false);
      setStage(ready ? "closed" : "confirm");
      if (ready) term.write(`\r\n\x1b[2m${t("serverUtilities.terminal.ended")}\x1b[0m\r\n`);
    };
    const input = term.onData((d) => {
      if (ws.readyState === WebSocket.OPEN) ws.send(encoder.encode(d));
    });
    window.addEventListener("resize", onResize);
    cleanup.current = () => {
      window.removeEventListener("resize", onResize);
      input.dispose();
      if (ws.readyState <= WebSocket.OPEN) ws.close();
      term.dispose();
    };
  };

  if (!canManage) {
    return (
      <div className="space-y-6">
        <UtilityHeader icon={<SquareTerminal className="h-5 w-5" />} title={t("serverUtilities.terminal.title")} />
        <Failed message={t("serverUtilities.terminal.noRight")} />
      </div>
    );
  }

  return (
    <div className="space-y-6">
      <UtilityHeader icon={<SquareTerminal className="h-5 w-5" />} title={t("serverUtilities.terminal.title")}>
        <NodePicker nodes={nodes} value={nodeId} onChange={setNodeId} />
        {(stage === "open" || stage === "closed") && (
          <Button
            variant="outline"
            size="sm"
            onClick={() => {
              cleanup.current();
              setStage("confirm");
            }}
          >
            <PlugZap className="mr-1.5 h-4 w-4" />
            {stage === "open" ? t("serverUtilities.terminal.disconnect") : t("serverUtilities.terminal.again")}
          </Button>
        )}
      </UtilityHeader>
      {!nodesLoading && nodes.length === 0 && <NoNodes error={nodesError} />}
      {error && <Failed message={error} />}
      {stage === "login" && (
        <Panel title={t("serverUtilities.terminal.step1")}>
          <form
            className="flex flex-col gap-3 sm:flex-row sm:items-end"
            onSubmit={(e) => {
              e.preventDefault();
              void lookUp();
            }}
          >
            <label className="flex-1 space-y-1.5 text-sm">
              <span className="font-medium">{t("serverUtilities.terminal.panelPassword")}</span>
              <Input
                type="password"
                autoComplete="current-password"
                value={panelPassword}
                onChange={(e) => setPanelPassword(e.target.value)}
                data-testid="su-term-sudo"
              />
            </label>
            <Button type="submit" disabled={busy || !panelPassword || !nodeId}>
              <KeyRound className="mr-1.5 h-4 w-4" />
              {t("serverUtilities.terminal.continue")}
            </Button>
          </form>
          <p className="mt-3 text-xs text-muted-foreground">{t("serverUtilities.terminal.why")}</p>
        </Panel>
      )}
      {stage === "confirm" && target && (
        <Panel title={t("serverUtilities.terminal.step2")}>
          <div className="mb-4 rounded-md border bg-muted/40 p-3 text-sm">
            <p className="flex items-center gap-2 font-medium">
              <ShieldCheck className="h-4 w-4 text-emerald-600" />
              {target.host}:{target.port}
            </p>
            <p className="mt-1 break-all font-mono text-xs" data-testid="su-term-hostkey">
              {target.host_key_sha256}
            </p>
            <p className="mt-2 text-xs text-muted-foreground">{t("serverUtilities.terminal.checkKey")}</p>
          </div>
          <form
            className="grid gap-3 sm:grid-cols-[1fr_2fr_auto] sm:items-end"
            onSubmit={(e) => {
              e.preventDefault();
              void connect().catch((err: Error) => {
                setBusy(false);
                toast({ title: t("common.error"), description: err.message, variant: "destructive" });
              });
            }}
          >
            <label className="space-y-1.5 text-sm">
              <span className="font-medium">{t("serverUtilities.terminal.user")}</span>
              <Input value={user} onChange={(e) => setUser(e.target.value.trim())} autoComplete="username" />
            </label>
            <label className="space-y-1.5 text-sm">
              <span className="font-medium">{t("serverUtilities.terminal.sshPassword")}</span>
              <Input
                type="password"
                autoComplete="off"
                value={sshPassword}
                onChange={(e) => setSshPassword(e.target.value)}
                data-testid="su-term-ssh-password"
              />
            </label>
            <Button type="submit" disabled={busy || !user || !sshPassword}>
              <Plug className="mr-1.5 h-4 w-4" />
              {t("serverUtilities.terminal.connect")}
            </Button>
          </form>
        </Panel>
      )}
      <div
        ref={screen}
        className={`h-[60vh] min-h-80 overflow-hidden rounded-lg border bg-[#1e1e1e] p-2 ${stage === "login" ? "hidden" : ""}`}
        data-testid="su-term-screen"
      />
    </div>
  );
}
