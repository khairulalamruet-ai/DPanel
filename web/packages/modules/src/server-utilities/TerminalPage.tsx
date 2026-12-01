import React, { useEffect, useRef, useState } from "react";
import { useParams } from "@tanstack/react-router";
import { Button } from "@builtpanel/ui";
import { useSession } from "@builtpanel/auth";
import { ExternalLink, RotateCcw, SquareTerminal } from "lucide-react";
import { useTranslation } from "@builtpanel/i18n";
import { terminalUrl } from "./api";
import { Failed, NoNodes, Panel, UtilityHeader, useNodes } from "./parts";

/** Where a node's terminal opens (a page of its own, in a new tab). */
export const terminalHref = (nodeId: string) => `/admin/terminal/${encodeURIComponent(nodeId)}`;

/**
 * Server utilities > Terminal: one button per server; each opens the server's root shell in a new tab,
 * signed in by the panel (no password).
 */
export function TerminalPage() {
  const { t } = useTranslation();
  const { hasPermission } = useSession();
  const { nodes, loading, error } = useNodes();
  return (
    <div className="space-y-6">
      <UtilityHeader icon={<SquareTerminal className="h-5 w-5" />} title={t("serverUtilities.terminal.title")} />
      {!hasPermission("admin.server.manage") ? (
        <Failed message={t("serverUtilities.terminal.noRight")} />
      ) : (
        <>
          {!loading && nodes.length === 0 && <NoNodes error={error} />}
          {nodes.length > 0 && (
            <Panel title={t("serverUtilities.terminal.servers")}>
              <div className="space-y-3">
                {nodes.map((n) => (
                  <div key={n.id} className="flex items-center justify-between gap-3 rounded-md border p-3">
                    <span className="font-medium">{n.name}</span>
                    <Button
                      onClick={() => window.open(terminalHref(n.id), "_blank", "noopener")}
                      data-testid={`su-term-open-${n.id}`}
                    >
                      <ExternalLink className="mr-1.5 h-4 w-4" />
                      {t("serverUtilities.terminal.open")}
                    </Button>
                  </div>
                ))}
              </div>
              <p className="mt-4 text-xs text-muted-foreground">{t("serverUtilities.terminal.how")}</p>
            </Panel>
          )}
        </>
      )}
    </div>
  );
}

type Stage = "connecting" | "open" | "closed" | "failed";

/** The terminal itself, filling its tab: root on the node, signed in by the panel. */
export function TerminalWindow({ nodeId: given }: { nodeId?: string } = {}) {
  const { t } = useTranslation();
  const params = useParams({ strict: false }) as { nodeId?: string };
  const nodeId = given ?? params.nodeId ?? "";
  const { nodes } = useNodes();
  const name = nodes.find((n) => n.id === nodeId)?.name ?? "";
  const [stage, setStage] = useState<Stage>("connecting");
  const [error, setError] = useState<string | null>(null);
  const [attempt, setAttempt] = useState(0);
  const screen = useRef<HTMLDivElement>(null);

  useEffect(() => {
    document.title = `${t("serverUtilities.terminal.title")}${name ? ` · ${name}` : ""}`;
  }, [name, t]);

  useEffect(() => {
    if (!nodeId || !screen.current) return;
    let cancelled = false;
    let cleanup = () => {};
    setStage("connecting");
    setError(null);
    void (async () => {
      const [{ Terminal }, { FitAddon }] = await Promise.all([import("@xterm/xterm"), import("@xterm/addon-fit")]);
      await import("@xterm/xterm/css/xterm.css");
      if (cancelled || !screen.current) return;
      const term = new Terminal({ cursorBlink: true, fontSize: 14 });
      const fit = new FitAddon();
      term.loadAddon(fit);
      screen.current.innerHTML = "";
      term.open(screen.current);
      fit.fit();
      term.write(`\x1b[2m${t("serverUtilities.terminal.connecting")}\x1b[0m\r\n`);
      const ws = new WebSocket(terminalUrl(nodeId));
      ws.binaryType = "arraybuffer";
      const encoder = new TextEncoder();
      let ready = false;
      const resize = () => {
        fit.fit();
        if (ready && ws.readyState === WebSocket.OPEN) {
          ws.send(JSON.stringify({ type: "resize", cols: term.cols, rows: term.rows }));
        }
      };
      ws.onopen = () => ws.send(JSON.stringify({ sso: true, cols: term.cols, rows: term.rows }));
      ws.onmessage = (ev) => {
        if (typeof ev.data === "string") {
          const msg = JSON.parse(ev.data) as { type: string; message?: string; reason?: string };
          if (msg.type === "ready") {
            ready = true;
            term.reset();
            setStage("open");
            resize();
            term.focus();
          } else if (msg.type === "error") {
            setError(msg.message ?? t("serverUtilities.terminal.failed"));
            setStage("failed");
          }
          return;
        }
        term.write(new Uint8Array(ev.data as ArrayBuffer));
      };
      ws.onclose = () => {
        if (ready) {
          setStage("closed");
          term.write(`\r\n\x1b[2m${t("serverUtilities.terminal.ended")}\x1b[0m\r\n`);
        } else {
          setStage((s) => (s === "connecting" ? "failed" : s));
        }
      };
      const input = term.onData((d) => {
        if (ws.readyState === WebSocket.OPEN) ws.send(encoder.encode(d));
      });
      window.addEventListener("resize", resize);
      cleanup = () => {
        window.removeEventListener("resize", resize);
        input.dispose();
        if (ws.readyState <= WebSocket.OPEN) ws.close();
        term.dispose();
      };
    })().catch((err: Error) => {
      setError(err.message);
      setStage("failed");
    });
    return () => {
      cancelled = true;
      cleanup();
    };
  }, [nodeId, attempt]);

  return (
    <div className="flex h-screen flex-col bg-[#1e1e1e] text-neutral-200" data-testid="su-term-window">
      <div className="flex items-center justify-between gap-3 border-b border-neutral-700 px-3 py-1.5 text-sm">
        <span className="flex items-center gap-2 font-medium">
          <SquareTerminal className="h-4 w-4" />
          root@{name || nodeId}
          <span className="text-xs text-neutral-400" data-testid="su-term-stage">
            {t(`serverUtilities.terminal.stage.${stage}`)}
          </span>
        </span>
        {(stage === "closed" || stage === "failed") && (
          <Button size="sm" variant="secondary" onClick={() => setAttempt((a) => a + 1)}>
            <RotateCcw className="mr-1.5 h-3.5 w-3.5" />
            {t("serverUtilities.terminal.again")}
          </Button>
        )}
      </div>
      {error && (
        <div className="border-b border-red-900 bg-red-950/60 px-3 py-2 text-sm text-red-200" role="alert">
          {error}
        </div>
      )}
      <div ref={screen} className="min-h-0 flex-1 p-1" data-testid="su-term-screen" />
    </div>
  );
}
