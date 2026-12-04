import { useEffect, useId, useMemo, useState, type FormEvent } from 'react';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { BellOff, BellRing } from 'lucide-react';
import { ApiError, getJson, sendJson } from '../lib/api';
import { useQuota } from '../lib/data';
import { fmtDateTime } from '../lib/format';
import { harnessName, quotaHarness } from '../lib/harness';
import { useSettings } from '../lib/settings';
import { Async, Command, Panel, SkeletonRows } from './ui';

/** `GET/PUT/DELETE /api/v1/quota/notifications/settings`: the options in effect, where they come from, and live snoozes. */
export interface NotificationSettings { notifications: boolean; early_notice_used_pct: number | null; muted_providers: string[] }
interface Report extends NotificationSettings { source: 'saved' | 'config'; snooze_minutes: number; snoozed: { provider: string; snoozed_until: string }[] }

export function readReport(raw: unknown): Report {
  const r = (raw && typeof raw === 'object' ? raw : {}) as Record<string, unknown>;
  const pct = typeof r.early_notice_used_pct === 'number' && r.early_notice_used_pct >= 1 && r.early_notice_used_pct <= 99 ? r.early_notice_used_pct : null;
  return {
    notifications: r.notifications !== false,
    early_notice_used_pct: pct,
    muted_providers: Array.isArray(r.muted_providers) ? r.muted_providers.filter((p): p is string => typeof p === 'string') : [],
    source: r.source === 'saved' ? 'saved' : 'config',
    snooze_minutes: typeof r.snooze_minutes === 'number' ? r.snooze_minutes : 30,
    snoozed: Array.isArray(r.snoozed) ? r.snoozed.filter((s): s is { provider: string; snoozed_until: string } => !!s && typeof s === 'object' && typeof (s as { provider?: unknown }).provider === 'string' && typeof (s as { snoozed_until?: unknown }).snoozed_until === 'string') : [],
  };
}

const sameSettings = (a: NotificationSettings, b: NotificationSettings) => a.notifications === b.notifications && a.early_notice_used_pct === b.early_notice_used_pct
  && [...a.muted_providers].sort().join('|').toLowerCase() === [...b.muted_providers].sort().join('|').toLowerCase();

/**
 * Settings › Quota notifications: Windows notices on or off, an opt-in early reminder at a percentage used, providers to
 * mute, and a 30-minute snooze per provider. Saved choices are stored by the service and win over [quota] in config.toml.
 */
export function QuotaNotificationsPanel() {
  const client = useQueryClient();
  const { timezone } = useSettings();
  const id = useId();
  const report = useQuery({ queryKey: ['quota/notifications/settings'], retry: false, refetchInterval: 60_000, queryFn: async ({ signal }) => readReport(await getJson<unknown>('quota/notifications/settings', undefined, signal)) });
  const current = useQuota('quota/current');
  const live = useQuota('quota/live');
  const [draft, setDraft] = useState<NotificationSettings | null>(null);
  const [early, setEarly] = useState(80);
  useEffect(() => {
    if (report.data && !draft) {
      setDraft({ notifications: report.data.notifications, early_notice_used_pct: report.data.early_notice_used_pct, muted_providers: report.data.muted_providers });
      if (report.data.early_notice_used_pct !== null) setEarly(report.data.early_notice_used_pct);
    }
  }, [report.data, draft]);
  // Providers the quota readings name, plus any already muted, so a muted provider with no reading can still be unmuted.
  const providers = useMemo(() => {
    const keys = new Set<string>();
    for (const r of current.data?.data ?? []) if (typeof r.provider === 'string') keys.add(r.provider);
    for (const h of live.data?.data ?? []) if (Array.isArray(h.windows) && h.windows.length && typeof (h.quota_key ?? h.harness) === 'string') keys.add(String(h.quota_key ?? h.harness));
    for (const p of report.data?.muted_providers ?? []) keys.add(p);
    return [...keys].sort();
  }, [current.data, live.data, report.data]);
  const done = (raw: unknown) => { const r = readReport(raw); client.setQueryData(['quota/notifications/settings'], r); setDraft({ notifications: r.notifications, early_notice_used_pct: r.early_notice_used_pct, muted_providers: r.muted_providers }); };
  const save = useMutation({ mutationFn: (s: NotificationSettings) => sendJson<unknown>('PUT', 'quota/notifications/settings', s), onSuccess: done });
  const reset = useMutation({ mutationFn: () => sendJson<unknown>('DELETE', 'quota/notifications/settings', undefined), onSuccess: done });
  const snooze = useMutation({
    mutationFn: (provider: string) => sendJson<{ provider: string; snoozed_until: string }>('POST', 'quota/notifications/snooze', { provider }),
    onSuccess: () => { void client.invalidateQueries({ queryKey: ['quota/notifications/settings'] }); },
  });
  const unsupported = report.error instanceof ApiError && (report.error.status === 404 || report.error.status === 405);
  const dirty = !!draft && !!report.data && !sameSettings(draft, report.data);
  const muted = (p: string) => !!draft?.muted_providers.some((m) => m.toLowerCase() === p.toLowerCase());
  const onSave = (e: FormEvent) => { e.preventDefault(); if (draft) save.mutate(draft); };
  const snoozedUntil = (p: string) => report.data?.snoozed.find((s) => s.provider.toLowerCase() === p.toLowerCase())?.snoozed_until ?? null;

  return (
    <Panel title="Quota notifications" sub="Windows notices from the local service" hint="A notice warns when the forecast backs running out before the reset, with the expected time and a band for faster and slower use. Each window gets at most one early reminder and one forecast warning, and a claimed notice is never repeated, even after a snooze or restart.">
      {unsupported ? (
        <div className="notify-legacy">
          <p className="fine">This service cannot change notification settings from the browser. Set them under <code>[quota]</code> in config.toml and restart it:</p>
          <pre className="copy-block-pre" tabIndex={0} role="region" aria-label="Notification settings for config.toml"><code>{'[quota]\nnotifications = true\nearly_notice_used_pct = 80\nmuted_providers = ["claude"]'}</code></pre>
          <p className="fine">To snooze from a terminal:</p>
          <Command text="runtrace quota-notify --snooze claude" />
        </div>
      ) : (
        <Async query={report} skeleton={<SkeletonRows rows={3} label="Loading notification settings" />} compact>
          {(r) => draft && (
            <div className="notify">
              <form className="notify-form" onSubmit={onSave} aria-label="Quota notification settings">
                <label className="check-field">
                  <input type="checkbox" checked={draft.notifications} onChange={(e) => setDraft({ ...draft, notifications: e.target.checked })} />
                  <span>Show Windows notices when a limit is forecast to run out</span>
                </label>
                <div className="notify-early">
                  <label className="check-field">
                    <input type="checkbox" checked={draft.early_notice_used_pct !== null} disabled={!draft.notifications} onChange={(e) => setDraft({ ...draft, early_notice_used_pct: e.target.checked ? early : null })} />
                    <span>Also remind me early, when a window reaches</span>
                  </label>
                  <label className="field notify-pct">
                    <span className="sr-only">Early reminder at percent used</span>
                    <input type="number" inputMode="numeric" min={1} max={99} step={1} value={draft.early_notice_used_pct ?? early} disabled={!draft.notifications || draft.early_notice_used_pct === null} aria-describedby={`${id}-pct`}
                      onChange={(e) => { const v = Math.round(Number(e.target.value)); setEarly(v); setDraft({ ...draft, early_notice_used_pct: v }); }} />
                  </label>
                  <span id={`${id}-pct`} className="fine">% used (1–99)</span>
                </div>
                <fieldset className="notify-mute" disabled={!draft.notifications}>
                  <legend>Mute providers</legend>
                  {providers.length === 0 ? <p className="fine">No provider has reported its limits yet.</p> : providers.map((p) => (
                    <label key={p} className="check-field">
                      <input type="checkbox" checked={muted(p)} onChange={(e) => setDraft({ ...draft, muted_providers: e.target.checked ? [...draft.muted_providers, p] : draft.muted_providers.filter((m) => m.toLowerCase() !== p.toLowerCase()) })} />
                      <span>{harnessName(quotaHarness(p))} <small className="fine mono">{p}</small></span>
                    </label>
                  ))}
                </fieldset>
                <div className="budget-actions">
                  <button type="submit" className="btn" disabled={!dirty || save.isPending || (draft.early_notice_used_pct !== null && !(draft.early_notice_used_pct >= 1 && draft.early_notice_used_pct <= 99))}>{save.isPending ? 'Saving…' : 'Save notifications'}</button>
                  {dirty && <button type="button" className="btn btn-quiet" onClick={() => { setDraft({ notifications: r.notifications, early_notice_used_pct: r.early_notice_used_pct, muted_providers: r.muted_providers }); save.reset(); }}>Discard changes</button>}
                  {r.source === 'saved' && !dirty && <button type="button" className="btn btn-quiet" disabled={reset.isPending} onClick={() => reset.mutate()}>Use config.toml again</button>}
                  <span role="status" className="fine">
                    {save.isError ? <span className="status status-crit">{(save.error as Error).message}</span>
                      : reset.isError ? <span className="status status-crit">{(reset.error as Error).message}</span>
                      : dirty ? 'Not saved yet.' : r.source === 'saved' ? 'Saved here; these win over config.toml.' : 'From config.toml.'}
                  </span>
                </div>
              </form>
              <section aria-labelledby={`${id}-snooze`} className="notify-snooze">
                <h3 id={`${id}-snooze`} className="command-group">Snooze</h3>
                <p className="fine">Stops new notices for one provider for {r.snooze_minutes} minutes.</p>
                {providers.length === 0 ? <p className="fine">Nothing to snooze yet.</p> : (
                  <ul className="notify-snooze-list">
                    {providers.map((p) => {
                      const until = snoozedUntil(p);
                      return (
                        <li key={p}>
                          <span>{until ? <BellOff size={14} aria-hidden="true" /> : <BellRing size={14} aria-hidden="true" />}{harnessName(quotaHarness(p))}</span>
                          <span className="fine">{until ? `Snoozed until ${fmtDateTime(until, timezone)}` : muted(p) ? 'Muted' : 'Notifying'}</span>
                          <button type="button" className="btn btn-quiet" disabled={snooze.isPending} onClick={() => snooze.mutate(p)} aria-label={`${until ? 'Snooze again' : `Snooze ${r.snooze_minutes} min`}: ${harnessName(quotaHarness(p))}`}>{until ? 'Snooze again' : `Snooze ${r.snooze_minutes} min`}</button>
                        </li>
                      );
                    })}
                  </ul>
                )}
                {snooze.isError && <p className="status status-crit" role="status">{(snooze.error as Error).message}</p>}
              </section>
            </div>
          )}
        </Async>
      )}
    </Panel>
  );
}
