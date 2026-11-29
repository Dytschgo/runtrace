import { useEffect, useId, useMemo, useState, type FormEvent } from 'react';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { CircleCheck, Plus, Trash2, TriangleAlert } from 'lucide-react';
import { getJson, sendJson } from '../lib/api';
import { useQuota } from '../lib/data';
import { fmtDuration, fmtInt } from '../lib/format';
import { fmtUsd } from '../lib/cost';
import { windowLabel } from '../lib/quota';
import { Async, Panel, SkeletonRows, Unknown } from './ui';

type Period = 'day' | 'thread' | 'session' | 'quota_window';
type Resource = 'tokens' | 'usd' | 'quota_pct';
export interface BudgetLimit { provider: string | null; period: Period; resource: Resource; limit: number; window: string | null }
export interface BudgetPolicy {
  estimate_margin_pct: number; forecast_safety_pct: number; max_quota_age_seconds: number; max_spend_age_seconds: number; reservation_seconds: number;
  limits: BudgetLimit[];
}
interface Constraint { period: Period; resource: Resource; provider: string | null; window: string | null; limit: number; remaining: number | null; headroom: number | null; problem: string | null }
interface Decision {
  allowed: boolean; reason?: string | null; constraints?: Constraint[]; binding_constraint?: Constraint | null;
  quota?: { provider: string; window: string; label?: string; used_percentage?: number; budget_projected_used_percentage?: number; age_seconds?: number }[];
  reservation_id?: string | null; expires_at?: string | null; suggested_smaller_estimate?: Record<string, number> | null; spend_data_age_seconds?: number | null;
}

const PERIODS: { value: Period; label: string }[] = [
  { value: 'day', label: 'Per day (UTC)' }, { value: 'thread', label: 'Per thread' }, { value: 'session', label: 'Per session' }, { value: 'quota_window', label: 'Per quota window' },
];
const RESOURCES: Record<Resource, string> = { tokens: 'Tokens', usd: 'US dollars', quota_pct: 'Quota % used' };
const KNOBS: { key: keyof Omit<BudgetPolicy, 'limits'>; label: string; min: number; max: number; unit: string; hint: string }[] = [
  { key: 'estimate_margin_pct', label: 'Estimate margin', min: 0, max: 400, unit: '%', hint: 'Added to every estimate before it is checked.' },
  { key: 'forecast_safety_pct', label: 'Forecast safety', min: 0, max: 100, unit: '%', hint: '0 checks against the expected forecast, 100 against its upper end.' },
  { key: 'max_quota_age_seconds', label: 'Oldest quota reading', min: 1, max: 3600, unit: 's', hint: 'An older reading denies quota checks.' },
  { key: 'max_spend_age_seconds', label: 'Oldest spend data', min: 1, max: 86400, unit: 's', hint: 'Older imported spend denies day and thread checks.' },
  { key: 'reservation_seconds', label: 'Hold for', min: 1, max: 3600, unit: 's', hint: 'How long an allowed estimate holds budget before it expires.' },
];

const amount = (resource: Resource, v: number | null) => (v === null ? null : resource === 'usd' ? fmtUsd(v) : resource === 'quota_pct' ? `${Math.round(v * 10) / 10} points` : `${fmtInt(v)} tokens`);
const PERIOD_WORDS: Record<Period, string> = { day: 'each UTC day', thread: 'each thread', session: 'each session', quota_window: 'quota window' };
const describe = (c: Pick<Constraint, 'period' | 'resource' | 'provider' | 'window'>) =>
  `${c.provider ?? 'All providers'} · ${c.period === 'quota_window' ? `${windowLabel(c.window ?? '', null)} window` : PERIOD_WORDS[c.period] ?? c.period} · ${RESOURCES[c.resource]}`;

/** The policy with every field present, so an older or partial answer never breaks the editor. */
function readPolicy(p: Partial<BudgetPolicy> | null | undefined): BudgetPolicy {
  const num = (v: unknown, d: number) => (typeof v === 'number' && Number.isFinite(v) ? v : d);
  return {
    estimate_margin_pct: num(p?.estimate_margin_pct, 30), forecast_safety_pct: num(p?.forecast_safety_pct, 50),
    max_quota_age_seconds: num(p?.max_quota_age_seconds, 180), max_spend_age_seconds: num(p?.max_spend_age_seconds, 900), reservation_seconds: num(p?.reservation_seconds, 300),
    limits: Array.isArray(p?.limits) ? p.limits.filter((l): l is BudgetLimit => !!l && typeof l === 'object' && typeof l.period === 'string') : [],
  };
}

/**
 * Spend budgets: the policy the service checks every `can_i_spend` against, editable here, and a check that shows the
 * headroom left under each limit right now. Settings saved here are stored by the service and win over config.toml.
 */
export function BudgetPanel() {
  const client = useQueryClient();
  const policy = useQuery({ queryKey: ['budget'], retry: false, queryFn: async ({ signal }) => readPolicy(await getJson<Partial<BudgetPolicy>>('budget', undefined, signal)) });
  const live = useQuota('quota/live');
  const windows = useMemo(() => {
    const out: { provider: string; window: string; label: string }[] = [];
    for (const h of live.data?.data ?? []) for (const w of (Array.isArray(h.windows) ? h.windows : []) as Record<string, unknown>[]) out.push({ provider: String(h.quota_key ?? h.harness), window: String(w.window), label: windowLabel(String(w.window), typeof w.label === 'string' ? w.label : null) });
    return out;
  }, [live.data]);
  const providers = useMemo(() => [...new Set(windows.map((w) => w.provider))], [windows]);
  const [draft, setDraft] = useState<BudgetPolicy | null>(null);
  useEffect(() => { if (policy.data && !draft) setDraft(policy.data); }, [policy.data, draft]);
  const save = useMutation({
    mutationFn: (p: BudgetPolicy) => sendJson<BudgetPolicy>('PUT', 'budget', p),
    onSuccess: (raw) => { const p = readPolicy(raw); client.setQueryData(['budget'], p); setDraft(p); },
  });
  const dirty = !!draft && !!policy.data && JSON.stringify(draft) !== JSON.stringify(policy.data);
  const setLimit = (i: number, patch: Partial<BudgetLimit>) => setDraft((d) => d && { ...d, limits: d.limits.map((l, k) => {
    if (k !== i) return l;
    const next = { ...l, ...patch };
    // A quota limit needs a provider and a window and counts quota points; the others never do.
    if (next.period === 'quota_window') return { ...next, resource: 'quota_pct', window: next.window ?? windows.find((w) => w.provider === next.provider)?.window ?? 'five_hour', provider: next.provider ?? providers[0] ?? 'codex' };
    return { ...next, resource: next.resource === 'quota_pct' ? 'tokens' : next.resource, window: null };
  }) });
  const onSave = (e: FormEvent) => { e.preventDefault(); if (draft) save.mutate(draft); };

  return (
    <Panel title="Budgets" sub="Stored by the local service" hint="Agents ask the service whether they can spend an estimate (the can_i_spend MCP tool and POST /api/v1/budget/can-i-spend). It answers from these limits, live quota and its forecast, and the work already held. With no limits set, only the providers' own quota ceilings apply. Daily limits reset at midnight UTC.">
      <Async query={policy} skeleton={<SkeletonRows rows={4} label="Loading budgets" />}>
        {() => draft && (
          <div className="budget">
            <form className="budget" onSubmit={onSave} aria-label="Budget limits">
              <h3 className="command-group">Limits</h3>
              {draft.limits.length === 0 && <p className="fine">No limits of your own. Every quota window may be used up to 100% of its ceiling.</p>}
              <div className="budget-limits">
                {draft.limits.map((l, i) => <LimitRow key={i} index={i} limit={l} providers={providers} windows={windows} onChange={(p) => setLimit(i, p)} onRemove={() => setDraft((d) => d && { ...d, limits: d.limits.filter((_, k) => k !== i) })} />)}
              </div>
              <div className="budget-actions">
                <button type="button" className="btn btn-quiet" onClick={() => setDraft((d) => d && { ...d, limits: [...d.limits, { provider: null, period: 'day', resource: 'usd', limit: 10, window: null }] })}><Plus size={14} aria-hidden="true" /> Add a limit</button>
              </div>
              <h3 className="command-group">How checks are made</h3>
              <div className="budget-knobs">
                {KNOBS.map((k) => (
                  <label key={k.key} className="field" title={k.hint}>
                    <span className="field-label">{k.label} ({k.unit})</span>
                    <input type="number" inputMode="decimal" min={k.min} max={k.max} step={k.unit === '%' ? 1 : 1} value={draft[k.key]} onChange={(e) => setDraft((d) => d && { ...d, [k.key]: Number(e.target.value) })} />
                  </label>
                ))}
              </div>
              <div className="budget-actions">
                <button type="submit" className="btn" disabled={!dirty || save.isPending}>{save.isPending ? 'Saving…' : 'Save budgets'}</button>
                {dirty && <button type="button" className="btn btn-quiet" onClick={() => { setDraft(policy.data ?? null); save.reset(); }}>Discard changes</button>}
                <span role="status" className="fine">{save.isError ? <span className="status status-crit">{(save.error as Error).message}</span> : save.isSuccess && !dirty ? 'Saved. The service checks against these from now on.' : dirty ? 'Not saved yet.' : ''}</span>
              </div>
            </form>
            <HeadroomCheck providers={providers} />
          </div>
        )}
      </Async>
    </Panel>
  );
}

function LimitRow({ index, limit: l, providers, windows, onChange, onRemove }: { index: number; limit: BudgetLimit; providers: string[]; windows: { provider: string; window: string; label: string }[]; onChange: (p: Partial<BudgetLimit>) => void; onRemove: () => void }) {
  const id = useId();
  const quota = l.period === 'quota_window';
  const own = windows.filter((w) => w.provider === l.provider);
  return (
    <div className="budget-limit" role="group" aria-label={`Limit ${index + 1}: ${describe(l)}`}>
      <label className="field"><span className="field-label">Provider</span>
        <input list={`${id}-providers`} value={l.provider ?? ''} placeholder={quota ? 'codex' : 'All providers'} onChange={(e) => onChange({ provider: e.target.value.trim() || null })} />
        <datalist id={`${id}-providers`}>{providers.map((p) => <option key={p} value={p} />)}</datalist>
      </label>
      <label className="field"><span className="field-label">Period</span>
        <select value={l.period} onChange={(e) => onChange({ period: e.target.value as Period })}>{PERIODS.map((p) => <option key={p.value} value={p.value}>{p.label}</option>)}</select>
      </label>
      {quota ? (
        <label className="field"><span className="field-label">Window</span>
          <input list={`${id}-windows`} value={l.window ?? ''} onChange={(e) => onChange({ window: e.target.value.trim() || null })} />
          <datalist id={`${id}-windows`}>{own.map((w) => <option key={w.window} value={w.window}>{w.label}</option>)}</datalist>
        </label>
      ) : (
        <label className="field"><span className="field-label">Counts</span>
          <select value={l.resource} onChange={(e) => onChange({ resource: e.target.value as Resource })}><option value="usd">US dollars</option><option value="tokens">Tokens</option></select>
        </label>
      )}
      <label className="field"><span className="field-label">{quota ? 'Use at most (% of window)' : l.resource === 'usd' ? 'Limit (USD)' : 'Limit (tokens)'}</span>
        <input type="number" inputMode="decimal" min={0} step={l.resource === 'usd' ? 0.01 : 1} max={quota ? 100 : undefined} value={l.limit} onChange={(e) => onChange({ limit: Number(e.target.value) })} />
      </label>
      <button type="button" className="icon-btn" aria-label={`Remove limit ${index + 1}`} title="Remove this limit" onClick={onRemove}><Trash2 size={14} aria-hidden="true" /></button>
    </div>
  );
}

/** Asks the service the same question an agent would, and shows the headroom under every limit. A check that was allowed holds budget, so it is released straight away. */
function HeadroomCheck({ providers }: { providers: string[] }) {
  const [provider, setProvider] = useState('');
  const [kind, setKind] = useState<'tokens' | 'usd' | 'quota_pct'>('quota_pct');
  const [value, setValue] = useState(1);
  const chosen = provider || providers[0] || 'codex';
  const check = useMutation({
    mutationFn: async () => {
      const decision = await sendJson<Decision>('POST', 'budget/can-i-spend', { provider: chosen, estimate: { [kind]: value }, purpose: 'dashboard_headroom_check' });
      // Only a look: what the check held is given back at once, so it never takes budget from real work.
      let released = false;
      if (decision.reservation_id) { try { await sendJson('POST', 'budget/release', { reservation_id: decision.reservation_id }); released = true; } catch { released = false; } }
      return { decision, released };
    },
  });
  const d = check.data?.decision;
  return (
    <form className="budget" onSubmit={(e) => { e.preventDefault(); check.mutate(); }} aria-label="Check headroom">
      <h3 className="command-group">Headroom now</h3>
      <div className="budget-knobs">
        <label className="field"><span className="field-label">Provider</span>
          <input list="budget-check-providers" value={provider} placeholder={chosen} onChange={(e) => setProvider(e.target.value.trim())} />
          <datalist id="budget-check-providers">{providers.map((p) => <option key={p} value={p} />)}</datalist>
        </label>
        <label className="field"><span className="field-label">Estimate in</span>
          <select value={kind} onChange={(e) => setKind(e.target.value as typeof kind)}><option value="quota_pct">Quota points</option><option value="tokens">Tokens</option><option value="usd">US dollars</option></select>
        </label>
        <label className="field"><span className="field-label">Estimate</span><input type="number" inputMode="decimal" min={0} step="any" value={value} onChange={(e) => setValue(Number(e.target.value))} /></label>
      </div>
      <div className="budget-actions">
        <button type="submit" className="btn" disabled={check.isPending}>{check.isPending ? 'Checking…' : 'Check headroom'}</button>
        <span className="fine">Asks exactly what an agent would ask; anything it holds is released straight away.</span>
      </div>
      <div role="status">
        {check.isError && <p className="status status-crit">{(check.error as Error).message}</p>}
        {d && (
          <div className="budget-result" data-allowed={d.allowed ? 'true' : 'false'}>
            <h3>{d.allowed ? <CircleCheck size={15} aria-hidden="true" /> : <TriangleAlert size={15} aria-hidden="true" />}{d.allowed ? 'This estimate fits' : 'This estimate would be refused'}</h3>
            {d.reason && <p className="fine">{d.reason}</p>}
            {d.constraints?.length ? (
              <div className="table-scroll card-table" tabIndex={0} role="region" aria-label="Headroom by limit">
                <table>
                  <thead><tr><th scope="col">Limit</th><th scope="col" className="num">Set at</th><th scope="col" className="num">Headroom now</th><th scope="col" className="num">Left after this estimate</th></tr></thead>
                  <tbody>{d.constraints.map((c, i) => (
                    <tr key={i}>
                      <td>{describe(c)}{c.problem && <small className="fine" style={{ display: 'block' }}>{c.problem}</small>}</td>
                      <td className="num" data-label="Set at">{amount(c.resource, c.limit)}</td>
                      <td className="num" data-label="Headroom now" title="What the limit leaves after usage, open reservations and, for quota, the forecast at the reset.">{c.headroom === null ? <Unknown label="Unknown" why={c.problem ?? 'Not measured.'} /> : <span className={c.headroom < 0 ? 'status status-crit' : undefined}>{amount(c.resource, c.headroom)}</span>}</td>
                      <td className="num" data-label="Left after this estimate" title="Headroom minus the estimate with its margin. Below zero, the estimate is refused.">{c.remaining === null ? <Unknown label="Unknown" why={c.problem ?? 'Not measured.'} /> : <span className={c.remaining < 0 ? 'status status-crit' : undefined}>{amount(c.resource, c.remaining)}</span>}</td>
                    </tr>
                  ))}</tbody>
                </table>
              </div>
            ) : <p className="fine">No limit applies to this provider and estimate.</p>}
            <p className="fine">
              {d.quota?.length ? <>Quota read {d.quota.map((q) => `${windowLabel(q.window, q.label ?? null)} ${q.age_seconds !== undefined ? `${fmtDuration(q.age_seconds * 1000)} ago` : ''}`.trim()).join(', ')}. </> : null}
              {d.reservation_id ? (check.data?.released ? 'The check was held as a reservation and released right away.' : 'The check is holding a reservation that could not be released; it expires by itself.') : 'Nothing was held.'}
              {d.suggested_smaller_estimate && <> A smaller estimate that fits: {Object.entries(d.suggested_smaller_estimate).map(([k, v]) => amount(k as Resource, v)).join(', ')}.</>}
            </p>
          </div>
        )}
      </div>
    </form>
  );
}
