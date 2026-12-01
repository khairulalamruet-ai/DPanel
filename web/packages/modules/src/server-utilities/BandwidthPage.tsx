import React, { useCallback, useEffect, useState } from "react";
import { Button, Input, useToast } from "@builtpanel/ui";
import { Gauge, ChevronLeft, ChevronRight } from "lucide-react";
import { useTranslation } from "@builtpanel/i18n";
import { bytes, loadBandwidth, percent, setBandwidthLimits, type Bandwidth } from "./api";
import { Donut, Facts, Failed, Loading, NoNodes, NodePicker, Panel, UtilityHeader, useNodes } from "./parts";

const GB = 1_000_000_000;

function shiftMonth(month: string, by: number): string {
  const [y, m] = month.split("-").map(Number);
  const d = new Date(Date.UTC(y, m - 1 + by, 1));
  return `${d.getUTCFullYear()}-${String(d.getUTCMonth() + 1).padStart(2, "0")}`;
}

function thisMonth(): string {
  const d = new Date();
  return `${d.getUTCFullYear()}-${String(d.getUTCMonth() + 1).padStart(2, "0")}`;
}

/** Received and sent per day of the month, as two areas. */
function DailyChart({ data }: { data: Bandwidth }) {
  const { t } = useTranslation();
  const w = 640;
  const h = 240;
  const pad = { l: 56, r: 12, t: 12, b: 28 };
  const max = Math.max(1, ...data.days.map((d) => Math.max(d.received_bytes, d.sent_bytes)));
  const n = data.days.length;
  const x = (i: number) => pad.l + (i / Math.max(1, n - 1)) * (w - pad.l - pad.r);
  const y = (v: number) => h - pad.b - (v / max) * (h - pad.t - pad.b);
  const path = (key: "received_bytes" | "sent_bytes") =>
    data.days.map((d, i) => `${i === 0 ? "M" : "L"}${x(i).toFixed(1)},${y(d[key]).toFixed(1)}`).join(" ");
  const area = (key: "received_bytes" | "sent_bytes") =>
    `${path(key)} L${x(n - 1).toFixed(1)},${y(0)} L${x(0).toFixed(1)},${y(0)} Z`;
  const ticks = [0, 0.25, 0.5, 0.75, 1].map((f) => f * max);
  return (
    <figure className="w-full" data-testid="su-bandwidth-chart">
      <svg viewBox={`0 0 ${w} ${h}`} className="h-auto w-full" role="img" aria-label={t("serverUtilities.bandwidth.chart")}>
        {ticks.map((v) => (
          <g key={v}>
            <line x1={pad.l} x2={w - pad.r} y1={y(v)} y2={y(v)} stroke="currentColor" className="text-border" strokeWidth="1" />
            <text x={pad.l - 6} y={y(v) + 3} textAnchor="end" className="fill-muted-foreground text-[10px]">
              {bytes(v, 0)}
            </text>
          </g>
        ))}
        {data.days
          .filter((d) => d.day === 1 || d.day % 5 === 0)
          .map((d) => (
            <text key={d.day} x={x(d.day - 1)} y={h - 8} textAnchor="middle" className="fill-muted-foreground text-[10px]">
              {d.day}
            </text>
          ))}
        <path d={area("sent_bytes")} className="fill-sky-400/25" />
        <path d={path("sent_bytes")} fill="none" className="stroke-sky-500" strokeWidth="2" />
        <path d={area("received_bytes")} className="fill-amber-400/25" />
        <path d={path("received_bytes")} fill="none" className="stroke-amber-500" strokeWidth="2" />
        {data.days.map((d, i) => (
          <g key={d.day}>
            <circle cx={x(i)} cy={y(d.sent_bytes)} r="2.5" className="fill-sky-500">
              <title>{`${d.day}: ${t("serverUtilities.bandwidth.out")} ${bytes(d.sent_bytes)}`}</title>
            </circle>
            <circle cx={x(i)} cy={y(d.received_bytes)} r="2.5" className="fill-amber-500">
              <title>{`${d.day}: ${t("serverUtilities.bandwidth.in")} ${bytes(d.received_bytes)}`}</title>
            </circle>
          </g>
        ))}
      </svg>
      <figcaption className="mt-2 flex justify-center gap-6 text-xs">
        <span className="flex items-center gap-1.5">
          <span className="inline-block h-3 w-3 rounded-sm bg-amber-500" /> {t("serverUtilities.bandwidth.in")}
        </span>
        <span className="flex items-center gap-1.5">
          <span className="inline-block h-3 w-3 rounded-sm bg-sky-500" /> {t("serverUtilities.bandwidth.out")}
        </span>
      </figcaption>
    </figure>
  );
}

export function BandwidthPage() {
  const { t } = useTranslation();
  const { toast } = useToast();
  const { nodes, nodeId, setNodeId, loading: nodesLoading, error: nodesError } = useNodes();
  const [month, setMonth] = useState(thisMonth());
  const [data, setData] = useState<Bandwidth | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [total, setTotal] = useState("");
  const [alert, setAlert] = useState("");
  const [saving, setSaving] = useState(false);

  const load = useCallback(async () => {
    if (!nodeId) return;
    setError(null);
    try {
      const d = await loadBandwidth(nodeId, month);
      setData(d);
      setTotal(d.total_gb ? String(d.total_gb) : "");
      setAlert(d.alert_gb ? String(d.alert_gb) : "");
    } catch (err) {
      setError((err as Error).message);
    }
  }, [nodeId, month]);
  useEffect(() => {
    void load();
  }, [load]);

  const parse = (s: string): number | null | "bad" => {
    if (s.trim() === "") return null;
    const v = Number(s);
    return Number.isInteger(v) && v >= 1 && v <= 100_000_000 ? v : "bad";
  };

  const save = async () => {
    const tv = parse(total);
    const av = parse(alert);
    if (tv === "bad" || av === "bad") {
      toast({ title: t("common.error"), description: t("serverUtilities.bandwidth.badNumber"), variant: "destructive" });
      return;
    }
    setSaving(true);
    try {
      await setBandwidthLimits(nodeId, tv, av);
      toast({ title: t("common.success"), description: t("serverUtilities.bandwidth.saved") });
      await load();
    } catch (err) {
      toast({ title: t("common.error"), description: (err as Error).message, variant: "destructive" });
    } finally {
      setSaving(false);
    }
  };

  const used = data ? data.received_bytes + data.sent_bytes : 0;
  const limit = data?.total_gb ? data.total_gb * GB : 0;

  return (
    <div className="space-y-6">
      <UtilityHeader icon={<Gauge className="h-5 w-5" />} title={t("serverUtilities.bandwidth.title")}>
        <NodePicker nodes={nodes} value={nodeId} onChange={setNodeId} />
      </UtilityHeader>
      {!nodesLoading && nodes.length === 0 && <NoNodes error={nodesError} />}
      {error && <Failed message={error} onRetry={() => void load()} />}
      <Panel title={t("serverUtilities.bandwidth.limits")}>
        <div className="grid gap-4 md:grid-cols-2">
          <label className="space-y-1.5 text-sm">
            <span className="font-medium">{t("serverUtilities.bandwidth.totalGb")}</span>
            <Input
              inputMode="numeric"
              value={total}
              onChange={(e) => setTotal(e.target.value)}
              placeholder={t("serverUtilities.bandwidth.unlimited")}
              data-testid="su-bw-total"
            />
            <span className="block text-xs text-muted-foreground">{t("serverUtilities.bandwidth.totalHelp")}</span>
          </label>
          <label className="space-y-1.5 text-sm">
            <span className="font-medium">{t("serverUtilities.bandwidth.alertGb")}</span>
            <Input
              inputMode="numeric"
              value={alert}
              onChange={(e) => setAlert(e.target.value)}
              placeholder={t("serverUtilities.bandwidth.noAlert")}
              data-testid="su-bw-alert"
            />
            <span className="block text-xs text-muted-foreground">{t("serverUtilities.bandwidth.alertHelp")}</span>
          </label>
        </div>
        <div className="mt-4 flex justify-center gap-2">
          <Button onClick={() => void save()} disabled={saving || !nodeId} data-testid="su-bw-save">
            {t("serverUtilities.save")}
          </Button>
          <Button
            variant="destructive"
            onClick={() => {
              setTotal("");
              setAlert("");
            }}
            disabled={saving}
          >
            {t("serverUtilities.reset")}
          </Button>
        </div>
      </Panel>
      {!data && !error && <Loading />}
      {data && (
        <>
          <div className="grid gap-6 md:grid-cols-2">
            <Panel title={t("serverUtilities.bandwidth.info")} testId="su-bw-info">
              <Facts
                rows={[
                  [
                    t("serverUtilities.bandwidth.totalGb"),
                    data.total_gb ? `${data.total_gb} GB` : t("serverUtilities.bandwidth.unlimited"),
                  ],
                  [t("serverUtilities.bandwidth.utilised"), `${(used / GB).toFixed(2)} GB`],
                  [t("serverUtilities.bandwidth.in"), bytes(data.received_bytes)],
                  [t("serverUtilities.bandwidth.out"), bytes(data.sent_bytes)],
                  [
                    t("serverUtilities.bandwidth.alertGb"),
                    data.alert_gb ? `${data.alert_gb} GB` : t("serverUtilities.bandwidth.na"),
                  ],
                ]}
              />
            </Panel>
            <Panel title={t("serverUtilities.bandwidth.utilization")}>
              <Donut
                value={limit > 0 ? percent(used, limit) : used > 0 ? 1 : 0}
                label={t("serverUtilities.used")}
                caption={`${(used / GB).toFixed(2)} GB`}
              />
            </Panel>
          </div>
          <Panel title={new Date(`${data.month}-01T00:00:00Z`).toLocaleDateString(undefined, { month: "short", year: "numeric", timeZone: "UTC" })}>
            <DailyChart data={data} />
            <p className="mt-2 text-center text-xs text-muted-foreground">{t("serverUtilities.bandwidth.utc")}</p>
            <div className="mt-4 flex justify-center gap-2">
              <Button variant="outline" onClick={() => setMonth((m) => shiftMonth(m, -1))} data-testid="su-bw-prev">
                <ChevronLeft className="mr-1 h-4 w-4" />
                {t("serverUtilities.bandwidth.prev")}
              </Button>
              <Button
                variant="outline"
                onClick={() => setMonth((m) => shiftMonth(m, 1))}
                disabled={month >= thisMonth()}
                data-testid="su-bw-next"
              >
                {t("serverUtilities.bandwidth.next")}
                <ChevronRight className="ml-1 h-4 w-4" />
              </Button>
            </div>
          </Panel>
        </>
      )}
    </div>
  );
}
