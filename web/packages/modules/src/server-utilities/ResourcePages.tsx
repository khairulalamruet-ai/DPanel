import React, { useCallback, useEffect, useState } from "react";
import { Button, Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@builtpanel/ui";
import { Cpu, HardDrive, MemoryStick, RefreshCw, Server } from "lucide-react";
import { useTranslation } from "@builtpanel/i18n";
import {
  bytes,
  loadHardware,
  loadStats,
  percent,
  type ServerHardware,
  type ServerStats,
} from "./api";
import { Donut, Facts, Failed, Loading, NoNodes, NodePicker, Panel, UtilityHeader, useNodes } from "./parts";

/** Loads the node's hardware (and, with `withStats`, a live reading) whenever the node changes. */
function useNodeData(nodeId: string, withStats: boolean) {
  const [hardware, setHardware] = useState<ServerHardware | null>(null);
  const [stats, setStats] = useState<ServerStats | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const load = useCallback(async () => {
    if (!nodeId) return;
    setLoading(true);
    setError(null);
    try {
      const [h, s] = await Promise.all([loadHardware(nodeId), withStats ? loadStats(nodeId) : Promise.resolve(null)]);
      setHardware(h);
      setStats(s);
    } catch (err) {
      setError((err as Error).message);
    } finally {
      setLoading(false);
    }
  }, [nodeId, withStats]);
  useEffect(() => {
    void load();
  }, [load]);
  return { hardware, stats, error, loading, reload: load };
}

function Shell({
  icon,
  titleKey,
  withStats,
  children,
}: {
  icon: React.ReactNode;
  titleKey: string;
  withStats: boolean;
  children: (h: ServerHardware, s: ServerStats | null) => React.ReactNode;
}) {
  const { t } = useTranslation();
  const { nodes, nodeId, setNodeId, loading: nodesLoading, error: nodesError } = useNodes();
  const { hardware, stats, error, loading, reload } = useNodeData(nodeId, withStats);
  return (
    <div className="space-y-6">
      <UtilityHeader icon={icon} title={t(titleKey)}>
        <NodePicker nodes={nodes} value={nodeId} onChange={setNodeId} />
        <Button variant="outline" size="sm" onClick={() => void reload()} disabled={loading} data-testid="su-refresh">
          <RefreshCw className={`mr-1.5 h-4 w-4 ${loading ? "animate-spin" : ""}`} />
          {t("serverUtilities.refresh")}
        </Button>
      </UtilityHeader>
      {error && <Failed message={error} onRetry={() => void reload()} />}
      {!nodesLoading && nodes.length === 0 && <NoNodes error={nodesError} />}
      {hardware ? children(hardware, stats) : !error && nodes.length > 0 && <Loading />}
    </div>
  );
}

export function CpuPage() {
  const { t } = useTranslation();
  return (
    <Shell icon={<Cpu className="h-5 w-5" />} titleKey="serverUtilities.cpu.title" withStats>
      {(h, s) => {
        const first = h.processors[0];
        return (
          <div className="grid gap-6 md:grid-cols-2">
            <Panel title={t("serverUtilities.cpu.info")} testId="su-cpu-info">
              <Facts
                rows={[
                  [t("serverUtilities.cpu.model"), first?.model || "—"],
                  [t("serverUtilities.cpu.vendor"), first?.vendor || "—"],
                  [t("serverUtilities.cpu.maxFrequency"), h.max_mhz > 0 ? `${h.max_mhz.toFixed(2)} MHz` : "—"],
                  [t("serverUtilities.cpu.cache"), first && first.cache_kib > 0 ? `${first.cache_kib} KB` : "—"],
                  [t("serverUtilities.cpu.cores"), String(h.processors.length)],
                  [t("serverUtilities.cpu.load"), s ? s.load.map((l) => l.toFixed(2)).join(" · ") : "—"],
                ]}
              />
            </Panel>
            <Panel title={t("serverUtilities.cpu.utilization")} testId="su-cpu-use">
              <Donut
                value={s?.cpu_percent ?? 0}
                label={t("serverUtilities.used")}
                caption={s ? `${s.cpu_percent.toFixed(1)}% / 100%` : undefined}
              />
              {s && s.cpu_cores_percent.length > 1 && (
                <div className="mt-4 space-y-1.5">
                  {s.cpu_cores_percent.map((p, i) => (
                    <div key={i} className="flex items-center gap-2 text-xs">
                      <span className="w-10 text-muted-foreground">#{i}</span>
                      <div className="h-2 flex-1 overflow-hidden rounded bg-muted">
                        <div className="h-full bg-primary" style={{ width: `${Math.min(100, p)}%` }} />
                      </div>
                      <span className="w-12 text-right tabular-nums">{p.toFixed(0)}%</span>
                    </div>
                  ))}
                </div>
              )}
            </Panel>
          </div>
        );
      }}
    </Shell>
  );
}

export function RamPage() {
  const { t } = useTranslation();
  return (
    <Shell icon={<MemoryStick className="h-5 w-5" />} titleKey="serverUtilities.ram.title" withStats={false}>
      {(h) => {
        const m = h.memory;
        const inUse = m.total - m.available;
        return (
          <div className="grid gap-6 md:grid-cols-2">
            <Panel title={t("serverUtilities.ram.info")} testId="su-ram-info">
              <Facts
                rows={[
                  [t("serverUtilities.ram.total"), bytes(m.total)],
                  [t("serverUtilities.ram.swap"), bytes(m.swap_total)],
                  [t("serverUtilities.ram.swapUsed"), bytes(m.swap_used)],
                  [t("serverUtilities.ram.utilised"), bytes(inUse)],
                  [t("serverUtilities.ram.available"), bytes(m.available)],
                ]}
              />
            </Panel>
            <Panel title={t("serverUtilities.ram.utilization")} testId="su-ram-use">
              <Donut
                value={percent(inUse, m.total)}
                label={t("serverUtilities.used")}
                caption={`${bytes(inUse)} / ${bytes(m.total)}`}
              />
            </Panel>
          </div>
        );
      }}
    </Shell>
  );
}

function FileSystems({ h }: { h: ServerHardware }) {
  const { t } = useTranslation();
  return (
    <div className="overflow-x-auto">
      <Table data-testid="su-filesystems">
        <TableHeader>
          <TableRow>
            <TableHead>{t("serverUtilities.disk.fileSystem")}</TableHead>
            <TableHead>{t("serverUtilities.disk.type")}</TableHead>
            <TableHead>{t("serverUtilities.disk.size")}</TableHead>
            <TableHead>{t("serverUtilities.disk.used")}</TableHead>
            <TableHead>{t("serverUtilities.disk.available")}</TableHead>
            <TableHead>{t("serverUtilities.disk.usePercent")}</TableHead>
            <TableHead>{t("serverUtilities.disk.mountPoint")}</TableHead>
          </TableRow>
        </TableHeader>
        <TableBody>
          {h.filesystems.map((f) => (
            <TableRow key={f.mount}>
              <TableCell className="font-mono text-xs">{f.source}</TableCell>
              <TableCell>{f.fstype}</TableCell>
              <TableCell>{bytes(f.size)}</TableCell>
              <TableCell>{bytes(f.used)}</TableCell>
              <TableCell>{bytes(f.available)}</TableCell>
              <TableCell>{percent(f.used, f.used + f.available)}%</TableCell>
              <TableCell className="font-mono text-xs">{f.mount}</TableCell>
            </TableRow>
          ))}
        </TableBody>
      </Table>
    </div>
  );
}

export function DiskPage() {
  const { t } = useTranslation();
  return (
    <Shell icon={<HardDrive className="h-5 w-5" />} titleKey="serverUtilities.disk.title" withStats={false}>
      {(h) => {
        const root = h.filesystems.find((f) => f.mount === "/") ?? h.filesystems[0];
        return (
          <>
            {root && (
              <div className="grid gap-6 md:grid-cols-2">
                <Panel title={t("serverUtilities.disk.info")} testId="su-disk-info">
                  <Facts
                    rows={[
                      [t("serverUtilities.disk.total"), bytes(root.size)],
                      [t("serverUtilities.disk.utilised"), bytes(root.used)],
                      [t("serverUtilities.disk.available"), bytes(root.available)],
                    ]}
                  />
                  <div className="mt-4">
                    <Donut
                      value={percent(root.used, root.used + root.available)}
                      label={t("serverUtilities.used")}
                      caption={`${bytes(root.used)} / ${bytes(root.size)}`}
                    />
                  </div>
                </Panel>
                <Panel title={t("serverUtilities.disk.inodes")} testId="su-inode-info">
                  <Facts
                    rows={[
                      [t("serverUtilities.disk.totalInodes"), root.inodes_total.toLocaleString()],
                      [t("serverUtilities.disk.utilised"), root.inodes_used.toLocaleString()],
                    ]}
                  />
                  <div className="mt-4">
                    <Donut
                      value={percent(root.inodes_used, root.inodes_total)}
                      label={t("serverUtilities.used")}
                      caption={`${root.inodes_used.toLocaleString()} / ${root.inodes_total.toLocaleString()}`}
                    />
                  </div>
                </Panel>
              </div>
            )}
            <Panel title={t("serverUtilities.disk.usage")}>
              <FileSystems h={h} />
            </Panel>
          </>
        );
      }}
    </Shell>
  );
}

export function ServerInfoPage() {
  const { t } = useTranslation();
  return (
    <Shell icon={<Server className="h-5 w-5" />} titleKey="serverUtilities.info.title" withStats={false}>
      {(h) => {
        const m = h.memory;
        const disks = h.disks.filter((d) => d.kind !== "part");
        return (
          <>
            <Panel title={t("serverUtilities.info.processors")} testId="su-info-cpus">
              <p className="mb-3 text-sm">
                {t("serverUtilities.info.totalProcessors")}: <span className="font-semibold">{h.processors.length}</span>
              </p>
              <div className="grid gap-3 sm:grid-cols-2 lg:grid-cols-3">
                {h.processors.map((p) => (
                  <div key={p.index} className="rounded-md border p-3 text-sm">
                    <p className="mb-1 font-semibold">
                      {t("serverUtilities.info.processor")} #{p.index}
                    </p>
                    <Facts
                      rows={[
                        [t("serverUtilities.cpu.vendor"), p.vendor || "—"],
                        [t("serverUtilities.info.name"), p.model || "—"],
                        [t("serverUtilities.info.speed"), p.mhz > 0 ? `${p.mhz.toFixed(3)} MHz` : "—"],
                        [t("serverUtilities.cpu.cache"), p.cache_kib > 0 ? `${p.cache_kib} KB` : "—"],
                      ]}
                    />
                  </div>
                ))}
              </div>
            </Panel>
            <Panel title={t("serverUtilities.info.memory")} testId="su-info-memory">
              <div className="overflow-x-auto">
                <Table>
                  <TableHeader>
                    <TableRow>
                      <TableHead />
                      <TableHead>{t("serverUtilities.info.total")}</TableHead>
                      <TableHead>{t("serverUtilities.info.used")}</TableHead>
                      <TableHead>{t("serverUtilities.info.free")}</TableHead>
                      <TableHead>{t("serverUtilities.info.shared")}</TableHead>
                      <TableHead>{t("serverUtilities.info.buffCache")}</TableHead>
                      <TableHead>{t("serverUtilities.info.available")}</TableHead>
                    </TableRow>
                  </TableHeader>
                  <TableBody>
                    <TableRow>
                      <TableCell className="font-medium">{t("serverUtilities.info.mem")}</TableCell>
                      <TableCell>{bytes(m.total)}</TableCell>
                      <TableCell>{bytes(m.used)}</TableCell>
                      <TableCell>{bytes(m.free)}</TableCell>
                      <TableCell>{bytes(m.shared)}</TableCell>
                      <TableCell>{bytes(m.buff_cache)}</TableCell>
                      <TableCell>{bytes(m.available)}</TableCell>
                    </TableRow>
                    <TableRow>
                      <TableCell className="font-medium">{t("serverUtilities.info.swapRow")}</TableCell>
                      <TableCell>{bytes(m.swap_total)}</TableCell>
                      <TableCell>{bytes(m.swap_used)}</TableCell>
                      <TableCell>{bytes(m.swap_total - m.swap_used)}</TableCell>
                      <TableCell />
                      <TableCell />
                      <TableCell />
                    </TableRow>
                  </TableBody>
                </Table>
              </div>
            </Panel>
            <Panel title={t("serverUtilities.info.physicalDisks")} testId="su-info-disks">
              {disks.length === 0 ? (
                <p className="text-sm text-muted-foreground">—</p>
              ) : (
                <ul className="space-y-2 text-sm">
                  {disks.map((d) => (
                    <li key={d.name}>
                      <span className="font-mono font-semibold">{d.name}</span>
                      <span className="text-muted-foreground">
                        {" "}
                        · {d.kind === "rom" ? t("serverUtilities.info.optical") : bytes(d.size)}
                        {d.model ? ` · ${d.model}` : ""}
                      </span>
                      {h.disks
                        .filter((p) => p.parent === d.name)
                        .map((p) => (
                          <div key={p.name} className="ml-6 font-mono text-xs text-muted-foreground">
                            └─ {p.name} · {bytes(p.size)}
                          </div>
                        ))}
                    </li>
                  ))}
                </ul>
              )}
            </Panel>
            <Panel title={t("serverUtilities.disk.usage")}>
              <FileSystems h={h} />
            </Panel>
            <Panel title={t("serverUtilities.info.system")} testId="su-info-system">
              <p className="break-all font-mono text-sm">{h.uname}</p>
            </Panel>
          </>
        );
      }}
    </Shell>
  );
}
