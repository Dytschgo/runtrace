import { useQuery } from '@tanstack/react-query';
import { CircleCheck, CircleSlash, Hourglass } from 'lucide-react';
import { getJson } from '../lib/api';
import { amountsText, amountText, readStatus, staleReasons, takenShare, tightest, type BudgetStatus, type Headroom } from '../lib/budgetStatus';
import { fmtDateTime, fmtDuration, fmtRelative } from '../lib/format';
import { harnessName, quotaHarness } from '../lib/harness';
import { windowLabel } from '../lib/quota';
import { useSettings } from '../lib/settings';
import { useUrl } from '../lib/url';
import { useMinute } from '../lib/data';
import { AppLink, Async, Panel, SkeletonRows, Unknown } from './ui';

/** The live budget view, refreshed every ten seconds: holds expire and decisions arrive while the page is open. */
export function useBudgetStatus(limit = 20) {
  return useQuery({
    queryKey: ['budget/status', limit],
    retry: false,
    refetchInterval: 10_000,
    queryFn: async ({ signal }) => readStatus(await getJson<unknown>('budget/status', new URLSearchParams({ limit: String(limit) }), signal)),
  });
}

const PERIOD_WORDS: Record<Headroom['period'], string> = { day: 'Today (UTC)', thread: 'Per thread', session: 'Per session', quota_window: 'Quota window' };
const who = (provider: string) => harnessName(quotaHarness(provider));
const limitName = (h: Headroom) => (h.period === 'quota_window'
  ? `${who(h.provider ?? 'unknown')} · ${windowLabel(h.window ?? '', null)}`
  : `${h.provider ? who(h.provider) : 'All providers'} · ${PERIOD_WORDS[h.period]}`);

/** A limit's headroom with a bar of how much is taken. Unknown headroom says why, and is never drawn as empty or full. */
function HeadroomRow({ h, tz }: { h: Headroom; tz: string }) {
  const share = takenShare(h);
  const tight = h.headroom !== null && h.limit > 0 && h.headroom / h.limit <= 0.2;
  return (
    <li className="live-headroom" data-tight={tight ? 'true' : undefined}>
      <span className="live-headroom-name">{limitName(h)}</span>
      <span className="live-headroom-bar" role="img" aria-label={share === null ? 'Headroom unknown' : `${Math.round(share * 100)}% of the limit taken`}>
        {share !== null && <span style={{ inlineSize: `${share * 100}%` }} />}
      </span>
      <span className="live-headroom-num">
        {h.headroom === null ? <Unknown label="Unknown" why={h.problem ?? 'Not measured yet.'} /> : <><b>{amountText(h.resource, Math.max(0, h.headroom))}</b> <small>of {amountText(h.resource, h.limit)} left</small></>}
      </span>
      {h.period === 'quota_window' && (h.used !== null || h.resetAt !== null) && (
        <small className="fine live-headroom-note">
          {h.used !== null && <>{Math.round(h.used)}% used{h.ageSeconds !== null ? ` ${fmtDuration(h.ageSeconds * 1000)} ago` : ''}</>}
          {h.projected !== null && <> · forecast {Math.round(h.projected)}% by the hold&apos;s end</>}
          {h.resetAt !== null && <> · resets {fmtDateTime(new Date(h.resetAt).toISOString(), tz)}</>}
        </small>
      )}
    </li>
  );
}

/**
 * Settings › Budgets, live: what agents hold right now, the headroom under every limit and quota window, and the recent
 * allowed or refused checks with the reason the service gave. The service keeps decisions in memory since it started.
 */
export function LiveBudgetPanel() {
  const status = useBudgetStatus(20);
  const { timezone } = useSettings();
  const now = useMinute();
  return (
    <Panel title="Budgets right now" sub="Refreshed every 10 seconds" hint="Holds are estimates an agent was allowed to spend and has not settled yet; each expires by itself. Headroom is what a limit leaves after usage, holds and, for quota, the forecast. Decisions are kept in memory, up to 100, since the service started.">
      <Async query={status} skeleton={<SkeletonRows rows={4} label="Loading live budgets" />} compact>
        {(s) => <LiveBudget s={s} now={Math.max(now, s.asOf ?? 0)} age={Date.now() - status.dataUpdatedAt} tz={timezone} />}
      </Async>
    </Panel>
  );
}

function LiveBudget({ s, now, age, tz }: { s: BudgetStatus; now: number; age: number; tz: string }) {
  const stale = staleReasons(s, age);
  return (
    <div className="live-budget">
      {stale.length > 0 && <div role="status"><ul className="live-stale">{stale.map((t) => <li key={t}><Hourglass size={13} aria-hidden="true" />{t}</li>)}</ul></div>}
      <section aria-labelledby="live-holds">
        <h3 id="live-holds" className="command-group">Held now</h3>
        {s.reservations.length === 0 ? <p className="fine">No agent is holding budget right now.</p> : (
          <div className="table-scroll card-table" tabIndex={0} role="region" aria-label="Active reservations">
            <table>
              <thead><tr><th scope="col">Agent</th><th scope="col">Provider</th><th scope="col">Estimate</th><th scope="col">Held</th><th scope="col">Expires</th></tr></thead>
              <tbody>{s.reservations.map((r) => (
                <tr key={r.id}>
                  <td data-label="Agent"><b>{r.agent}</b>{r.sessionId && <small className="fine live-sub">session {r.sessionId}</small>}</td>
                  <td data-label="Provider">{who(r.provider)}{r.model && <small className="fine live-sub mono">{r.model}</small>}</td>
                  <td data-label="Estimate">{amountsText(r.estimate)}</td>
                  <td data-label="Held" title="The estimate with the safety margin, which is what counts against the limits.">{amountsText(r.held)}</td>
                  <td data-label="Expires">{r.expiresAt === null ? <Unknown label="Not reported" /> : r.expiresAt <= now ? 'expiring' : `in ${fmtDuration(r.expiresAt - now)}`}</td>
                </tr>
              ))}</tbody>
            </table>
          </div>
        )}
      </section>
      <section aria-labelledby="live-room">
        <h3 id="live-room" className="command-group">Headroom</h3>
        {s.budgets.length === 0 && s.quotaWindows.length === 0 ? <p className="fine">No limit applies yet: set one below, or wait for a quota reading.</p> : (
          <ul className="live-headrooms">
            {s.budgets.map((h, i) => <HeadroomRow key={`b${i}`} h={h} tz={tz} />)}
            {s.quotaWindows.map((h, i) => <HeadroomRow key={`q${i}`} h={h} tz={tz} />)}
          </ul>
        )}
        {s.budgets.length === 0 && s.quotaWindows.length > 0 && <p className="fine">No limits of your own: the quota windows above may be used up to the providers&apos; ceilings.</p>}
      </section>
      <section aria-labelledby="live-decisions">
        <h3 id="live-decisions" className="command-group">Recent decisions</h3>
        {s.decisions.length === 0 ? <p className="fine">No agent has asked since the service started.</p> : (
          <ol className="live-decisions">
            {s.decisions.map((d, i) => (
              <li key={i} data-allowed={d.allowed ? 'true' : 'false'}>
                <span className={d.allowed ? 'status status-good' : 'status status-warn'}>{d.allowed ? <CircleCheck size={13} aria-hidden="true" /> : <CircleSlash size={13} aria-hidden="true" />}{d.allowed ? 'Allowed' : 'Refused'}</span>
                <span className="live-decision-who"><b>{d.agent}</b> · {who(d.provider)} · {amountsText(d.estimate)}</span>
                {d.at !== null && <time className="fine" dateTime={new Date(d.at).toISOString()} title={fmtDateTime(new Date(d.at).toISOString(), tz)}>{fmtRelative(new Date(d.at).toISOString(), now)}</time>}
                {d.reason && <p className="fine live-decision-why">{d.reason}</p>}
              </li>
            ))}
          </ol>
        )}
      </section>
    </div>
  );
}

/** The Quota page's compact view: how many holds, the tightest limit, and the latest decision, with a way to the full view. */
export function BudgetCard() {
  const status = useBudgetStatus(1);
  const { hrefPage } = useUrl();
  const now = useMinute();
  return (
    <Panel title="Budgets right now" className="budget-card" action={<AppLink className="link" href={hrefPage('Settings')}>Settings › Budgets</AppLink>}>
      <Async query={status} skeleton={<SkeletonRows rows={2} label="Loading live budgets" />} compact>
        {(s) => {
          const t = tightest([...s.budgets, ...s.quotaWindows]);
          const last = s.decisions[0];
          const at = Math.max(now, s.asOf ?? 0);
          const stale = staleReasons(s, Date.now() - status.dataUpdatedAt);
          return (
            <dl className="facts budget-card-facts">
              <div><dt>Held now</dt><dd>{s.reservations.length ? `${s.reservations.length} ${s.reservations.length === 1 ? 'hold' : 'holds'} by ${[...new Set(s.reservations.map((r) => r.agent))].join(', ')}` : 'Nothing held'}</dd></div>
              <div><dt>Least headroom</dt><dd>{t && t.headroom !== null ? <>{limitName(t)}: <b>{amountText(t.resource, Math.max(0, t.headroom))}</b> left</> : <Unknown label="No limit measured" why="No budget or quota window has a measured headroom yet." />}</dd></div>
              <div><dt>Last decision</dt><dd>{last ? <>{last.allowed ? 'Allowed' : 'Refused'} {last.at !== null ? fmtRelative(new Date(last.at).toISOString(), at) : ''}{last.reason ? <span className="fine live-decision-why">{last.reason}</span> : null}</> : 'No agent has asked since the service started'}</dd></div>
              {stale.length > 0 && <div><dt>Note</dt><dd className="fine">{stale[0]}</dd></div>}
            </dl>
          );
        }}
      </Async>
    </Panel>
  );
}
