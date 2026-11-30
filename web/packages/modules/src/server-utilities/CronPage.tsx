import React, { useCallback, useEffect, useState } from "react";
import {
  Button,
  Dialog,
  DialogContent,
  DialogFooter,
  DialogHeader,
  DialogTitle,
  Input,
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
  useToast,
} from "@builtpanel/ui";
import { Timer, Play, Pencil, Trash2, Plus, Info } from "lucide-react";
import { useTranslation } from "@builtpanel/i18n";
import type { JobView } from "../cron/api";
import {
  changeAccountCron,
  createAccountCron,
  deleteAccountCron,
  listAccountCron,
  listHostingChoices,
  runAccountCron,
  type CronJobInput,
  type HostingChoice,
} from "./api";
import { Failed, Loading, Panel, UtilityHeader } from "./parts";

const EMPTY: CronJobInput = { name: "", schedule: "0 * * * *", command: "", timeout_seconds: 300, enabled: true };

function JobDialog({
  open,
  job,
  onClose,
  onSave,
}: {
  open: boolean;
  job: CronJobInput;
  onClose: () => void;
  onSave: (job: CronJobInput) => Promise<void>;
}) {
  const { t } = useTranslation();
  const [draft, setDraft] = useState<CronJobInput>(job);
  const [saving, setSaving] = useState(false);
  useEffect(() => setDraft(job), [job, open]);
  const fields = draft.schedule.trim().split(/\s+/);
  const part = (i: number) => fields[i] ?? "";
  const setPart = (i: number, v: string) => {
    const next = [0, 1, 2, 3, 4].map((k) => (k === i ? v : part(k) || "*"));
    setDraft({ ...draft, schedule: next.join(" ") });
  };
  const names = [
    t("serverUtilities.cron.minute"),
    t("serverUtilities.cron.hour"),
    t("serverUtilities.cron.day"),
    t("serverUtilities.cron.month"),
    t("serverUtilities.cron.weekday"),
  ];
  return (
    <Dialog open={open} onOpenChange={(o) => !o && onClose()}>
      <DialogContent className="max-w-xl">
        <DialogHeader>
          <DialogTitle>{t("serverUtilities.cron.dialogTitle")}</DialogTitle>
        </DialogHeader>
        <div className="space-y-4">
          <label className="block space-y-1.5 text-sm">
            <span className="font-medium">{t("serverUtilities.cron.name")}</span>
            <Input value={draft.name} onChange={(e) => setDraft({ ...draft, name: e.target.value })} data-testid="su-cron-name" />
          </label>
          <div className="grid grid-cols-5 gap-2">
            {names.map((n, i) => (
              <label key={n} className="space-y-1 text-xs">
                <span className="font-medium">{n}</span>
                <Input value={part(i)} onChange={(e) => setPart(i, e.target.value.trim())} className="font-mono" />
              </label>
            ))}
          </div>
          <p className="text-xs text-muted-foreground">{t("serverUtilities.cron.utc")}</p>
          <label className="block space-y-1.5 text-sm">
            <span className="font-medium">{t("serverUtilities.cron.command")}</span>
            <Input
              value={draft.command}
              onChange={(e) => setDraft({ ...draft, command: e.target.value })}
              className="font-mono"
              data-testid="su-cron-command"
            />
          </label>
          <div className="flex items-center gap-4">
            <label className="flex items-center gap-2 text-sm">
              <input
                type="checkbox"
                checked={draft.enabled}
                onChange={(e) => setDraft({ ...draft, enabled: e.target.checked })}
              />
              {t("serverUtilities.cron.enabled")}
            </label>
            <label className="flex items-center gap-2 text-sm">
              {t("serverUtilities.cron.timeout")}
              <Input
                className="w-24"
                inputMode="numeric"
                value={String(draft.timeout_seconds)}
                onChange={(e) => setDraft({ ...draft, timeout_seconds: Number(e.target.value) || 0 })}
              />
            </label>
          </div>
        </div>
        <DialogFooter>
          <Button variant="outline" onClick={onClose}>
            {t("common.cancel")}
          </Button>
          <Button
            disabled={saving || !draft.name.trim() || !draft.command.trim()}
            onClick={async () => {
              setSaving(true);
              try {
                await onSave(draft);
              } finally {
                setSaving(false);
              }
            }}
            data-testid="su-cron-save"
          >
            {t("serverUtilities.save")}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

export function CronPage() {
  const { t } = useTranslation();
  const { toast } = useToast();
  const [accounts, setAccounts] = useState<HostingChoice[] | null>(null);
  const [tenantId, setTenantId] = useState("");
  const [jobs, setJobs] = useState<JobView[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [editing, setEditing] = useState<{ id: string | null; job: CronJobInput } | null>(null);

  useEffect(() => {
    listHostingChoices()
      .then((list) => {
        setAccounts(list);
        setTenantId((c) => c || list[0]?.tenantId || "");
      })
      .catch((err: Error) => setError(err.message));
  }, []);

  const load = useCallback(async () => {
    if (!tenantId) return;
    setError(null);
    setJobs(null);
    try {
      setJobs((await listAccountCron(tenantId)).items);
    } catch (err) {
      setError((err as Error).message);
    }
  }, [tenantId]);
  useEffect(() => {
    void load();
  }, [load]);

  const fail = (err: unknown) =>
    toast({ title: t("common.error"), description: (err as Error).message, variant: "destructive" });

  const save = async (job: CronJobInput) => {
    try {
      if (editing?.id) await changeAccountCron(tenantId, editing.id, job);
      else await createAccountCron(tenantId, job);
      toast({ title: t("common.success"), description: t("serverUtilities.cron.saved") });
      setEditing(null);
      await load();
    } catch (err) {
      fail(err);
    }
  };

  return (
    <div className="space-y-6">
      <UtilityHeader icon={<Timer className="h-5 w-5" />} title={t("serverUtilities.cron.title")}>
        <Button onClick={() => setEditing({ id: null, job: EMPTY })} disabled={!tenantId} data-testid="su-cron-add">
          <Plus className="mr-1.5 h-4 w-4" />
          {t("serverUtilities.cron.add")}
        </Button>
      </UtilityHeader>
      <Panel title={t("serverUtilities.cron.jobs")}>
        <div className="mb-4 flex flex-wrap items-center justify-center gap-2 text-sm">
          <span className="text-muted-foreground">{t("serverUtilities.cron.forUser")}</span>
          <select
            className="h-9 min-w-48 rounded-md border border-input bg-background px-3 text-sm"
            value={tenantId}
            onChange={(e) => setTenantId(e.target.value)}
            data-testid="su-cron-user"
          >
            {(accounts ?? []).map((a) => (
              <option key={a.tenantId} value={a.tenantId}>
                {a.username} ({a.nodeName})
              </option>
            ))}
          </select>
        </div>
        {error && <Failed message={error} onRetry={() => void load()} />}
        {accounts && accounts.length === 0 && (
          <p className="py-6 text-center text-sm text-muted-foreground">{t("serverUtilities.cron.noAccounts")}</p>
        )}
        {tenantId && !jobs && !error && <Loading />}
        {jobs && (
          <div className="overflow-x-auto">
            <Table data-testid="su-cron-table">
              <TableHeader>
                <TableRow>
                  <TableHead>{t("serverUtilities.cron.minute")}</TableHead>
                  <TableHead>{t("serverUtilities.cron.hour")}</TableHead>
                  <TableHead>{t("serverUtilities.cron.day")}</TableHead>
                  <TableHead>{t("serverUtilities.cron.month")}</TableHead>
                  <TableHead>{t("serverUtilities.cron.weekday")}</TableHead>
                  <TableHead>{t("serverUtilities.cron.command")}</TableHead>
                  <TableHead className="text-right">{t("serverUtilities.cron.option")}</TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {jobs.length === 0 && (
                  <TableRow>
                    <TableCell colSpan={7} className="py-6 text-center text-muted-foreground">
                      {t("serverUtilities.cron.none")}
                    </TableCell>
                  </TableRow>
                )}
                {jobs.map((j) => {
                  const f = j.schedule.split(/\s+/);
                  return (
                    <TableRow key={j.id} className={j.enabled ? "" : "opacity-60"}>
                      {[0, 1, 2, 3, 4].map((i) => (
                        <TableCell key={i} className="font-mono">
                          {f[i]}
                        </TableCell>
                      ))}
                      <TableCell>
                        <p className="font-medium">{j.name}</p>
                        <p className="break-all font-mono text-xs text-muted-foreground">{j.command}</p>
                      </TableCell>
                      <TableCell className="whitespace-nowrap text-right">
                        <Button
                          variant="ghost"
                          size="icon"
                          title={t("serverUtilities.cron.run")}
                          onClick={() =>
                            runAccountCron(tenantId, j.id)
                              .then(() => toast({ title: t("common.success"), description: t("serverUtilities.cron.runAsked") }))
                              .catch(fail)
                          }
                        >
                          <Play className="h-4 w-4" />
                        </Button>
                        <Button
                          variant="ghost"
                          size="icon"
                          title={t("serverUtilities.cron.edit")}
                          onClick={() =>
                            setEditing({
                              id: j.id,
                              job: {
                                name: j.name,
                                schedule: j.schedule,
                                command: j.command,
                                timeout_seconds: j.timeout_seconds,
                                enabled: j.enabled,
                              },
                            })
                          }
                        >
                          <Pencil className="h-4 w-4" />
                        </Button>
                        <Button
                          variant="ghost"
                          size="icon"
                          title={t("serverUtilities.cron.delete")}
                          onClick={() => {
                            if (!window.confirm(t("serverUtilities.cron.confirmDelete", { name: j.name }))) return;
                            deleteAccountCron(tenantId, j.id).then(load).catch(fail);
                          }}
                        >
                          <Trash2 className="h-4 w-4 text-destructive" />
                        </Button>
                      </TableCell>
                    </TableRow>
                  );
                })}
              </TableBody>
            </Table>
          </div>
        )}
        <p className="mt-4 flex items-start gap-2 text-xs text-muted-foreground">
          <Info className="mt-0.5 h-3.5 w-3.5 shrink-0" />
          {t("serverUtilities.cron.rootNote")}
        </p>
      </Panel>
      {editing && <JobDialog open job={editing.job} onClose={() => setEditing(null)} onSave={save} />}
    </div>
  );
}
