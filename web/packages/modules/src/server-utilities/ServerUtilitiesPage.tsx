import React from "react";
import { useParams } from "@tanstack/react-router";
import { Power } from "lucide-react";
import { useTranslation } from "@builtpanel/i18n";
import { useSession } from "@builtpanel/auth";
import { ServerRebootTab } from "../server-tools/tabs/ServerRebootTab";
import { CpuPage, DiskPage, RamPage, ServerInfoPage } from "./ResourcePages";
import { BandwidthPage } from "./BandwidthPage";
import { CronPage } from "./CronPage";
import { MailPreferencesPage, NewsPage, NoticesPage } from "./InfoPages";
import { TerminalPage } from "./TerminalPage";
import { Failed, NoNodes, NodePicker, UtilityHeader, useNodes } from "./parts";

/** The tools of the Server utilities menu, in its order (Contact manager is the notification channels page). */
export const SERVER_UTILITIES = [
  "terminal",
  "cpu",
  "ram",
  "disk",
  "bandwidth",
  "reboot",
  "cron",
  "notices",
  "info",
  "news",
  "mail",
] as const;
export type ServerUtility = (typeof SERVER_UTILITIES)[number];

function RebootPage() {
  const { t } = useTranslation();
  const { hasPermission } = useSession();
  const { nodes, nodeId, setNodeId, loading: nodesLoading, error: nodesError } = useNodes();
  const name = nodes.find((n) => n.id === nodeId)?.name ?? "";
  return (
    <div className="space-y-6">
      <UtilityHeader icon={<Power className="h-5 w-5" />} title={t("serverUtilities.reboot.title")}>
        <NodePicker nodes={nodes} value={nodeId} onChange={setNodeId} />
      </UtilityHeader>
      {!nodesLoading && nodes.length === 0 && <NoNodes error={nodesError} />}
      {nodeId && (
        <ServerRebootTab
          key={nodeId}
          nodeId={nodeId}
          nodeName={name}
          nodeHostname={name}
          canManage={hasPermission("admin.server.manage")}
        />
      )}
    </div>
  );
}

export function ServerUtilitiesPage({ tool: given }: { tool?: string } = {}) {
  const { t } = useTranslation();
  const params = useParams({ strict: false }) as { tool?: string };
  const tool = (given ?? params.tool ?? "cpu") as ServerUtility;
  switch (tool) {
    case "terminal":
      return <TerminalPage />;
    case "cpu":
      return <CpuPage />;
    case "ram":
      return <RamPage />;
    case "disk":
      return <DiskPage />;
    case "bandwidth":
      return <BandwidthPage />;
    case "reboot":
      return <RebootPage />;
    case "cron":
      return <CronPage />;
    case "notices":
      return <NoticesPage />;
    case "info":
      return <ServerInfoPage />;
    case "news":
      return <NewsPage />;
    case "mail":
      return <MailPreferencesPage />;
    default:
      return <Failed message={t("serverUtilities.unknown")} />;
  }
}
