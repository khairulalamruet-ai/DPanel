import React from "react";
import { describe, it, expect, vi } from "vitest";
import { render, screen, fireEvent } from "@testing-library/react";
import { AppShell } from "./AppShell";

vi.mock("@builtpanel/auth", () => ({
  useSession: () => ({
    data: { user: { username: "root", name: "root", email: "root@example.com" }, permissions: [], features: [] },
    logout: vi.fn(),
    hasPermission: () => true,
    hasFeature: () => true,
  }),
  saveLocalePreference: vi.fn(),
}));

vi.mock("./ThemeToggle", () => ({ ThemeToggle: () => null }));

vi.mock("@builtpanel/i18n", () => ({
  useTranslation: () => ({ t: (k: string) => k }),
  LanguageSwitcher: () => null,
}));

describe("AppShell", () => {
  it("keeps the account below the menu instead of on top of its last entries", () => {
    const many = Array.from({ length: 40 }, (_, i) => ({
      id: `item-${i}`,
      labelKey: `item ${i}`,
      icon: null,
      href: `/x${i}`,
    }));
    render(
      <AppShell title="Panel" navItems={many}>
        <p>page</p>
      </AppShell>,
    );
    const account = screen.getByTestId("sidebar-account");
    expect(account.className).not.toContain("absolute");
    expect(account.className).toContain("shrink-0");
    // The menu's own box scrolls, so a long menu never runs under the account.
    expect(account.previousElementSibling?.className).toContain("overflow-y-auto");
    expect(screen.getByTestId("app-sidebar").className).toContain("flex-col");
  });

  it("shows a submenu as a group that opens and closes", () => {
    render(
      <AppShell
        title="Panel"
        navItems={[
          {
            id: "server-utilities",
            labelKey: "serverUtilities.nav",
            icon: null,
            href: "/admin/server-utilities/cpu",
            children: [
              { id: "su-cpu", labelKey: "CPU", icon: null, href: "/admin/server-utilities/cpu" },
              { id: "su-ram", labelKey: "RAM", icon: null, href: "/admin/server-utilities/ram" },
            ],
          },
        ]}
      >
        <p>page</p>
      </AppShell>,
    );
    const toggle = screen.getByRole("button", { name: /serverUtilities.nav/ });
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(screen.queryByText("RAM")).toBeNull();
    fireEvent.click(toggle);
    expect(toggle).toHaveAttribute("aria-expanded", "true");
    expect(screen.getByText("RAM").closest("a")).toHaveAttribute("href", "/admin/server-utilities/ram");
  });
});
