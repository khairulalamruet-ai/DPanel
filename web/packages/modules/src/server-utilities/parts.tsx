import React, { useEffect, useState } from "react";
import { Card, CardContent } from "@builtpanel/ui";
import { useTranslation } from "@builtpanel/i18n";
import { listNodeChoices, type NodeChoice } from "./api";

/** The page's title strip, with what goes on its right (a node picker, a button). */
export function UtilityHeader({
  icon,
  title,
  subtitle,
  children,
}: {
  icon: React.ReactNode;
  title: string;
  subtitle?: string;
  children?: React.ReactNode;
}) {
  return (
    <Card>
      <CardContent className="flex flex-col gap-3 p-5 sm:flex-row sm:items-center sm:justify-between">
        <div className="flex items-center gap-3">
          <div className="flex h-10 w-10 shrink-0 items-center justify-center rounded-lg bg-primary/10 text-primary">
            {icon}
          </div>
          <div>
            <h1 className="text-xl font-semibold tracking-tight">{title}</h1>
            {subtitle && <p className="text-sm text-muted-foreground">{subtitle}</p>}
          </div>
        </div>
        {children && <div className="flex flex-wrap items-center gap-2">{children}</div>}
      </CardContent>
    </Card>
  );
}

/** The nodes, with the one picked (the first at the start), and why they could not be read. */
export function useNodes(): {
  nodes: NodeChoice[];
  nodeId: string;
  setNodeId: (id: string) => void;
  loading: boolean;
  error: string | null;
} {
  const [nodes, setNodes] = useState<NodeChoice[]>([]);
  const [nodeId, setNodeId] = useState("");
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => {
    listNodeChoices()
      .then((list) => {
        setNodes(list);
        setNodeId((current) => current || list[0]?.id || "");
      })
      .catch((err: Error & { code?: string; status?: number }) =>
        setError(`${err.message}${err.code ? ` (${err.code})` : err.status ? ` (${err.status})` : ""}`),
      )
      .finally(() => setLoading(false));
  }, []);
  return { nodes, nodeId, setNodeId, loading, error };
}

/** What the page shows when there is no node to ask: the reason, or where to add one. */
export function NoNodes({ error }: { error: string | null }) {
  const { t } = useTranslation();
  if (error) return <Failed message={t("serverUtilities.nodesFailed", { error })} />;
  return (
    <div className="rounded-md border p-4 text-sm" role="status">
      {t("serverUtilities.noNodes")}{" "}
      <a href="/nodes" className="font-medium text-primary underline">
        {t("serverUtilities.openNodes")}
      </a>
    </div>
  );
}

/** A node picker; with one node it only names it. */
export function NodePicker({
  nodes,
  value,
  onChange,
}: {
  nodes: NodeChoice[];
  value: string;
  onChange: (id: string) => void;
}) {
  const { t } = useTranslation();
  if (nodes.length <= 1) {
    return nodes[0] ? (
      <span className="rounded-md border px-3 py-1.5 text-sm text-muted-foreground" data-testid="su-node-name">
        {t("serverUtilities.node")}: <span className="font-medium text-foreground">{nodes[0].name}</span>
      </span>
    ) : null;
  }
  return (
    <label className="flex items-center gap-2 text-sm">
      <span className="text-muted-foreground">{t("serverUtilities.node")}</span>
      <select
        className="h-9 rounded-md border border-input bg-background px-3 text-sm"
        value={value}
        onChange={(e) => onChange(e.target.value)}
        data-testid="su-node-picker"
      >
        {nodes.map((n) => (
          <option key={n.id} value={n.id}>
            {n.name}
          </option>
        ))}
      </select>
    </label>
  );
}

/** A ring that shows a share, with the share in the middle. */
export function Donut({ value, label, caption }: { value: number; label: string; caption?: string }) {
  const r = 42;
  const c = 2 * Math.PI * r;
  const v = Math.min(100, Math.max(0, value));
  const tone = v >= 90 ? "text-destructive" : v >= 75 ? "text-amber-500" : "text-primary";
  return (
    <div className="flex flex-col items-center gap-2">
      <svg viewBox="0 0 100 100" className="h-36 w-36" role="img" aria-label={`${Math.round(v)}% ${label}`}>
        <circle cx="50" cy="50" r={r} fill="none" stroke="currentColor" strokeWidth="10" className="text-muted" />
        <circle
          cx="50"
          cy="50"
          r={r}
          fill="none"
          stroke="currentColor"
          strokeWidth="10"
          strokeLinecap="round"
          strokeDasharray={`${(v / 100) * c} ${c}`}
          transform="rotate(-90 50 50)"
          className={tone}
        />
        <text x="50" y="50" textAnchor="middle" className="fill-foreground text-[16px] font-semibold">
          {Math.round(v)}%
        </text>
        <text x="50" y="64" textAnchor="middle" className="fill-muted-foreground text-[8px]">
          {label}
        </text>
      </svg>
      {caption && <p className="text-sm text-muted-foreground">{caption}</p>}
    </div>
  );
}

/** A titled panel. */
export function Panel({ title, children, testId }: { title: string; children: React.ReactNode; testId?: string }) {
  return (
    <Card data-testid={testId}>
      <div className="border-b bg-muted/40 px-5 py-3 text-sm font-semibold">{title}</div>
      <CardContent className="p-5">{children}</CardContent>
    </Card>
  );
}

/** Name and value lines. */
export function Facts({ rows }: { rows: [string, React.ReactNode][] }) {
  return (
    <dl className="grid grid-cols-[auto_1fr] gap-x-4 gap-y-2 text-sm">
      {rows.map(([name, value]) => (
        <React.Fragment key={name}>
          <dt className="font-medium text-muted-foreground">{name}</dt>
          <dd className="break-words">{value}</dd>
        </React.Fragment>
      ))}
    </dl>
  );
}

export function Loading() {
  const { t } = useTranslation();
  return <p className="py-8 text-center text-sm text-muted-foreground">{t("common.loading")}</p>;
}

export function Failed({ message, onRetry }: { message: string; onRetry?: () => void }) {
  const { t } = useTranslation();
  return (
    <div className="rounded-md border border-destructive/40 bg-destructive/5 p-4 text-sm text-destructive" role="alert">
      {message}
      {onRetry && (
        <button className="ml-3 underline" onClick={onRetry}>
          {t("serverUtilities.retry")}
        </button>
      )}
    </div>
  );
}
