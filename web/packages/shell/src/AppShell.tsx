import React, { useState } from "react";
import { useSession, saveLocalePreference } from "@builtpanel/auth";
import { LanguageSwitcher, useTranslation } from "@builtpanel/i18n";
import { ThemeToggle } from "./ThemeToggle";
import {
  Menu,
  X,
  Server,
  LayoutDashboard,
  Globe,
  Users,
  Settings,
  LogOut,
  ChevronDown,
} from "lucide-react";

export interface NavItem {
  id: string;
  labelKey: string;
  icon: React.ReactNode;
  href: string;
  permission?: string;
  feature?: string;
  /** A submenu, opened and closed by the item. */
  children?: NavItem[];
}

const linkClass =
  "flex items-center gap-3 rounded-md px-3 py-2 text-sm font-medium text-muted-foreground hover:bg-accent hover:text-accent-foreground transition-colors";

function currentPath(): string {
  return typeof window !== "undefined" ? window.location.pathname : "";
}

/** A menu item with a submenu: open while one of its pages is shown, or when clicked. */
function NavGroup({ item, label }: { item: NavItem; label: (key: string) => string }) {
  const path = currentPath();
  const here = (item.children ?? []).some((c) => path === c.href || path.startsWith(`${c.href}/`));
  const [open, setOpen] = useState(here);
  return (
    <div data-testid={`nav-group-${item.id}`}>
      <button
        type="button"
        onClick={() => setOpen((o) => !o)}
        className={`${linkClass} w-full justify-between ${here ? "text-foreground" : ""}`}
        aria-expanded={open}
      >
        <span className="flex items-center gap-3">
          {item.icon}
          <span>{label(item.labelKey)}</span>
        </span>
        <ChevronDown className={`h-4 w-4 transition-transform ${open ? "rotate-180" : ""}`} />
      </button>
      {open && (
        <div className="ml-4 mt-1 space-y-0.5 border-l pl-2">
          {(item.children ?? []).map((c) => (
            <a
              key={c.id}
              href={c.href}
              className={`${linkClass} py-1.5 ${path === c.href ? "bg-accent text-accent-foreground" : ""}`}
              aria-current={path === c.href ? "page" : undefined}
            >
              {c.icon}
              <span>{label(c.labelKey)}</span>
            </a>
          ))}
        </div>
      )}
    </div>
  );
}

export interface AppShellProps {
  title: string;
  navItems?: NavItem[];
  headerActions?: React.ReactNode;
  /** A strip above the page (for example the update notice). */
  banner?: React.ReactNode;
  children: React.ReactNode;
}

export function AppShell({ title, navItems, headerActions, banner, children }: AppShellProps) {
  const { data: session, logout } = useSession();
  const { t } = useTranslation();
  const [sidebarOpen, setSidebarOpen] = useState(false);

  const defaultNavItems: NavItem[] = [
    {
      id: "dashboard",
      labelKey: "common.dashboard",
      icon: <LayoutDashboard className="h-4 w-4" />,
      href: "/",
      permission: "dashboard.read",
    },
    {
      id: "domains",
      labelKey: "common.domains",
      icon: <Globe className="h-4 w-4" />,
      href: "/domains",
      permission: "domains.read",
      feature: "domains",
    },
    {
      id: "users",
      labelKey: "common.users",
      icon: <Users className="h-4 w-4" />,
      href: "/users",
      permission: "users.read",
    },
    {
      id: "settings",
      labelKey: "common.settings",
      icon: <Settings className="h-4 w-4" />,
      href: "/settings",
      permission: "settings.read",
    },
  ];

  const items = navItems || defaultNavItems;

  return (
    <div className="min-h-screen bg-background text-foreground font-sans">
      {session?.branding?.customCss && (
        <style id="builtpanel-live-custom-css" dangerouslySetInnerHTML={{ __html: session.branding.customCss }} />
      )}
      {/* Mobile Top Navigation */}
      <div className="flex items-center justify-between border-b px-4 py-3 md:hidden">
        <div className="flex items-center gap-2">
          <button
            onClick={() => setSidebarOpen(!sidebarOpen)}
            className="rounded p-1 text-muted-foreground hover:bg-muted"
            aria-label="Toggle Menu"
          >
            {sidebarOpen ? <X className="h-5 w-5" /> : <Menu className="h-5 w-5" />}
          </button>
          <div className="flex items-center gap-2 font-bold text-lg text-primary">
            {session?.branding?.logoUrl ? (
              <img src={session.branding.logoUrl} alt="Logo" className="h-5 w-auto object-contain" />
            ) : (
              <Server className="h-5 w-5 text-primary" />
            )}
            <span data-testid="mobile-brand-title">{session?.branding?.companyName || title}</span>
          </div>
        </div>
        <div className="flex items-center gap-2">
          {headerActions}
          <LanguageSwitcher onChange={(l) => void saveLocalePreference(l)} />
          <ThemeToggle />
        </div>
      </div>

      <div className="flex">
        {/* Sidebar */}
        <aside
          className={`fixed inset-y-0 left-0 z-40 w-64 transform flex-col border-r bg-card p-4 transition-transform duration-200 ease-in-out md:sticky md:top-0 md:h-screen md:translate-x-0 ${
            sidebarOpen ? "flex translate-x-0" : "-translate-x-0 hidden md:flex"
          }`}
          data-testid="app-sidebar"
        >
          <div className="hidden md:flex shrink-0 items-center gap-2 px-2 py-4 border-b">
            {session?.branding?.logoUrl ? (
              <img src={session.branding.logoUrl} alt="Logo" className="h-6 w-auto object-contain" />
            ) : (
              <Server className="h-6 w-6 text-primary" />
            )}
            <span className="text-xl font-bold tracking-tight text-primary" data-testid="app-brand-title">
              {session?.branding?.companyName || title}
            </span>
          </div>

          {/* The menu scrolls on its own; the account stays below it, never on top of it. */}
          <div className="min-h-0 flex-1 overflow-y-auto py-4">
            <nav className="space-y-1">
              {items.map((item) =>
                item.children && item.children.length > 0 ? (
                  <NavGroup key={item.id} item={item} label={(k) => t(k)} />
                ) : (
                  <a key={item.id} href={item.href} className={linkClass}>
                    {item.icon}
                    <span>{t(item.labelKey)}</span>
                  </a>
                ),
              )}
            </nav>
          </div>

          {session?.user && (
            <div className="shrink-0 border-t pt-4" data-testid="sidebar-account">
              <div className="flex items-center justify-between px-2 py-1">
                <div className="flex items-center gap-3 overflow-hidden">
                  <div className="h-8 w-8 rounded-full bg-primary/20 flex items-center justify-center text-primary font-bold text-xs shrink-0">
                    {session.user.username.slice(0, 2).toUpperCase()}
                  </div>
                  <div className="overflow-hidden">
                    <p className="text-sm font-medium truncate">{session.user.name}</p>
                    <p className="text-xs text-muted-foreground truncate">{session.user.email}</p>
                  </div>
                </div>
                <button
                  onClick={() => logout()}
                  className="rounded p-1.5 text-muted-foreground hover:bg-destructive/10 hover:text-destructive transition-colors shrink-0"
                  aria-label={t("common.logout")}
                  title={t("common.logout")}
                >
                  <LogOut className="h-4 w-4" />
                </button>
              </div>
            </div>
          )}
        </aside>

        {/* Main Content Area */}
        <div className="flex-1 flex flex-col min-h-screen">
          <header className="hidden md:flex h-16 items-center justify-between border-b px-6 bg-card">
            <div>
              <h2 className="text-sm font-medium text-muted-foreground">
                {t("common.welcome")}, <span className="font-semibold text-foreground">{session?.user?.name || "User"}</span>
              </h2>
            </div>
            <div className="flex items-center gap-3">
              {headerActions}
              <LanguageSwitcher onChange={(l) => void saveLocalePreference(l)} />
              <ThemeToggle />
              <button
                onClick={() => logout()}
                className="inline-flex items-center gap-1.5 rounded-md border border-input bg-background px-2.5 py-1.5 text-xs font-medium shadow-sm transition-colors hover:bg-destructive/10 hover:text-destructive focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
                aria-label={t("common.logout")}
                title={t("common.logout")}
              >
                <LogOut className="h-3.5 w-3.5" />
                <span className="hidden lg:inline">{t("common.logout")}</span>
              </button>
            </div>
          </header>

          {banner}
          <main className="flex-1 p-6 md:p-8">
            {children}
          </main>
        </div>
      </div>
    </div>
  );
}
