import React from "react";
import { useParams } from "@tanstack/react-router";
import { useTranslation } from "@builtpanel/i18n";
import { KeyRound } from "lucide-react";
import { UtilityHeader } from "../server-utilities/parts";
import { ApiKeysPage } from "./ApiKeysPage";
import { McpPage } from "./McpPage";

export type CredentialsTab = "keys" | "mcp";

/** API Credentials > API Keys and MCP Configuration. */
export function ApiCredentialsPage({ tab: given }: { tab?: string }) {
  const { t } = useTranslation();
  const params = useParams({ strict: false }) as { tab?: string };
  const tab: CredentialsTab = (given ?? params.tab) === "mcp" ? "mcp" : "keys";
  return (
    <div className="space-y-6">
      <UtilityHeader
        icon={<KeyRound className="h-5 w-5" />}
        title={tab === "mcp" ? t("apiKeys.menu.mcp") : t("apiKeys.menu.keys")}
        subtitle={tab === "mcp" ? t("apiKeys.mcpSubtitle") : t("apiKeys.keysSubtitle")}
      />
      {tab === "mcp" ? <McpPage /> : <ApiKeysPage />}
    </div>
  );
}
