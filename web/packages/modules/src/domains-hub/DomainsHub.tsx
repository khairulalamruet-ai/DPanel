import React from "react";
import { useTranslation } from "@builtpanel/i18n";
import { AdminDomainsPage } from "../domains/AdminDomainsPage";
import { DnsEditorPage } from "../dns/DnsEditorPage";
import { VhostTemplatesPage } from "../vhost/VhostTemplatesPage";
import { ErrorPagesPage } from "../error-pages/ErrorPagesPage";
import { RateLimitsPage } from "./RateLimitsPage";
import { ZoneTemplatesPage } from "./ZoneTemplatesPage";

export type DomainsTab = "domains" | "dns" | "rate-limiting" | "zone-templates" | "page-templates" | "vhost-templates";

/** The tabs, with the path of each (the first is the Domains page itself). */
export const DOMAINS_TABS: { key: DomainsTab; href: string; labelKey: string; label: string }[] = [
  { key: "domains", href: "/domains", labelKey: "domainsHub.domains", label: "Domains" },
  { key: "dns", href: "/domains/dns", labelKey: "domainsHub.dns", label: "DNS zone editor" },
  { key: "rate-limiting", href: "/domains/rate-limiting", labelKey: "domainsHub.rateLimiting", label: "Rate limiting" },
  { key: "zone-templates", href: "/domains/zone-templates", labelKey: "domainsHub.zoneTemplates", label: "Zone templates" },
  { key: "page-templates", href: "/domains/page-templates", labelKey: "domainsHub.pageTemplates", label: "Domain templates" },
  { key: "vhost-templates", href: "/domains/vhost-templates", labelKey: "domainsHub.vhostTemplates", label: "VirtualHost templates" },
];

export interface DomainsHubProps {
  tab: DomainsTab;
  onNavigate: (href: string) => void;
}

/** Everything about the server's domains for the administrator, one tab a page. */
export function DomainsHub({ tab, onNavigate }: DomainsHubProps) {
  const { t } = useTranslation();
  return (
    <div className="space-y-6" data-testid="domains-hub">
      <nav
        className="-mx-1 flex gap-1 overflow-x-auto border-b"
        role="tablist"
        aria-label={t("domainsHub.tabs", "Domain settings")}
      >
        {DOMAINS_TABS.map((x) => {
          const active = x.key === tab;
          return (
            <a
              key={x.key}
              href={x.href}
              role="tab"
              aria-selected={active}
              data-testid={`domains-tab-${x.key}`}
              onClick={(e) => {
                e.preventDefault();
                onNavigate(x.href);
              }}
              className={`shrink-0 border-b-2 px-3 py-2.5 text-sm font-medium transition-colors ${
                active
                  ? "border-primary text-primary"
                  : "border-transparent text-muted-foreground hover:text-foreground"
              }`}
            >
              {t(x.labelKey, x.label)}
            </a>
          );
        })}
      </nav>
      <div role="tabpanel">
        {tab === "domains" && <AdminDomainsPage />}
        {tab === "dns" && <DnsEditorPage scope="admin" />}
        {tab === "rate-limiting" && <RateLimitsPage />}
        {tab === "zone-templates" && <ZoneTemplatesPage />}
        {tab === "page-templates" && <ErrorPagesPage />}
        {tab === "vhost-templates" && <VhostTemplatesPage />}
      </div>
    </div>
  );
}
