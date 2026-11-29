import React, { useCallback, useEffect, useState } from "react";
import { useTranslation } from "@builtpanel/i18n";
import { apiFetch } from "@builtpanel/api";
import { ArrowUpCircle, Loader2, X } from "lucide-react";
import { PanelUpdateStatus } from "./types";

/** How often the banner asks again (asking makes the panel look for a new release when its last
 * look is more than five minutes old). */
const EVERY_MS = 5 * 60 * 1000;

export interface UpdateBannerProps {
  /** Opens the update page (where the update is confirmed with the password). */
  onOpen: (href: string) => void;
  href?: string;
}

/**
 * A strip above every admin page when a newer Built Panel is on offer, with a button to the
 * update page. Shows the update while it runs. Hidden for administrators who may not read the
 * update status, and until the next page load once hidden.
 */
export function UpdateBanner({ onOpen, href = "/update" }: UpdateBannerProps) {
  const { t } = useTranslation();
  const [status, setStatus] = useState<PanelUpdateStatus | null>(null);
  const [hidden, setHidden] = useState(false);

  const load = useCallback(async () => {
    try {
      setStatus(await apiFetch<PanelUpdateStatus>("/api/v1/admin/update/status"));
    } catch {
      // No right to read it, or the panel is restarting: show nothing.
      setStatus(null);
    }
  }, []);

  useEffect(() => {
    void load();
    const timer = window.setInterval(() => void load(), EVERY_MS);
    return () => window.clearInterval(timer);
  }, [load]);

  const offer = status?.available_update;
  const running = status?.run?.state === "running" ? status.run : null;
  if (hidden || !status || (!offer && !running)) return null;

  return (
    <div
      role="status"
      data-testid="update-banner"
      className="flex flex-wrap items-center gap-3 border-b border-primary/20 bg-primary/10 px-6 py-2.5 text-sm"
    >
      {running ? (
        <Loader2 className="h-4 w-4 shrink-0 animate-spin text-primary" aria-hidden="true" />
      ) : (
        <ArrowUpCircle className="h-4 w-4 shrink-0 text-primary" aria-hidden="true" />
      )}
      <span className="flex-1 min-w-0 text-foreground">
        {running
          ? t("update.bannerRunning", "Updating to {{version}}…", { version: running.version })
          : t("update.bannerAvailable", "Built Panel {{version}} is available (this server runs {{current}}).", {
              version: offer!.version,
              current: status.current_version,
            })}
      </span>
      {!running && (
        <button
          type="button"
          onClick={() => onOpen(href)}
          data-testid="update-banner-open"
          className="inline-flex items-center rounded-md bg-primary px-3 py-1.5 text-xs font-semibold text-primary-foreground shadow-sm hover:bg-primary/90 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
        >
          {t("update.bannerUpdate", "Update now")}
        </button>
      )}
      <button
        type="button"
        onClick={() => setHidden(true)}
        aria-label={t("update.bannerDismiss", "Hide")}
        title={t("update.bannerDismiss", "Hide")}
        className="rounded-md p-1 text-muted-foreground hover:bg-primary/10 hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
      >
        <X className="h-4 w-4" />
      </button>
    </div>
  );
}
