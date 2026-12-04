import { useMemo, useState } from 'react';
import { CircleCheck, CircleGauge, OctagonAlert, RotateCcw, TrendingDown, TriangleAlert } from 'lucide-react';
import { BudgetCard } from '../components/LiveBudget';
import { Async, EmptyState, PageHeader, Panel, QualityBadge, Skeleton, Unknown } from '../components/ui';
import { useFilters, useMinute, useQuota, useQuotaSamples } from '../lib/data';
import { fmtDateTime, fmtShortDateTime, fmtDuration, fmtPct, fmtRelative, isKnown } from '../lib/format';
import { harnessColor, harnessFamily, harnessName, quotaHarness } from '../lib/harness';
import { providerIcon } from '../lib/icons';
import { freshness, keepGoing, leftBand, leftOf, MAX_QUOTA_GAP, QUOTA_LOW, quotaCards, quotaTrack, warns, windowLabel, type Forecast, type ForecastPoint, type KeepGoing, type QuotaCard, type QuotaReading, type SilentHarness } from '../lib/quota';
import { useSettings } from '../lib/settings';

type Row = Record<string, unknown>;

/** Quota is stored under the account's name (claude, codex, grok…); people know it by the harness that spends it. */
const agentName = (p: unknown) => (typeof p === 'string' ? harnessName(quotaHarness(p)) : 'Agent');
const colorOf = (p: unknown) => (typeof p === 'string' ? harnessColor(quotaHarness(p)) : 'var(--ink-2)');
const pct = (v: number, digits = 0) => fmtPct(v / 100, digits);
const DAY = 86_400_000;
const iso = (t: number) => new Date(t).toISOString();
/** Window labels the harnesses gave, by account and window, for the history that only stores the window's id. */
type Labels = Map<string, string>;
const labelOf = (labels: Labels, provider: unknown, window: unknown) => windowLabel(String(window ?? ''), labels.get(`${provider}|${window}`) ?? null);

export default function Quota() {
  const { timezone } = useSettings();
  const scope = useFilters();
  const current = useQuota('quota/current');
  const live = useQuota('quota/live');
  const windows = useQuota('quota/windows');
  const resets = useQuota('quota/resets');
  const notifications = useQuota('quota/notifications');
  const alert = notifications.data?.data?.[0];
  // A week, like every other page.
  const [days, setDays] = useState(7);
  const now = useMinute();
  const since = useMemo(() => new Date(Math.floor((now - days * DAY) / 3_600_000) * 3_600_000).toISOString(), [now, days]);
  const samples = useQuotaSamples(since);
  // A service from before the live view does not know the route, so it simply has no live answer.
  const liveRows = useMemo(() => live.data?.data ?? [], [live.data]);
  const labels = useMemo(() => {
    const m: Labels = new Map();
    for (const h of liveRows) for (const w of (Array.isArray(h.windows) ? h.windows : []) as Row[]) if (typeof w.label === 'string') m.set(`${h.quota_key ?? h.harness}|${w.window}`, w.label);
    return m;
  }, [liveRows]);

  return (
    <>
      <PageHeader title="Quota and Resets" />
      {(scope.instance || scope.status) && <p className="fine" role="status"><strong>Installation-wide quota.</strong> These readings and alert status span all machines and run statuses; they are not attributed to individual runs.</p>}
      <p className="fine">{notifications.isPending ? 'Checking Windows alert status…' : alert?.state === 'disabled' ? 'Windows alerts are off.' : alert?.state === 'failed' ? 'Windows did not confirm displaying a quota warning. Check Windows notification settings; claimed warnings are not repeated.' : alert?.state === 'ready' ? 'Windows alerts are enabled at 20% and 5% left, once per window.' : alert?.state === 'unsupported' ? 'Native quota alerts require Windows.' : 'Windows alert status has not been reported.'}{typeof alert?.checked_at === 'string' && <> Last checked {fmtDateTime(alert.checked_at, timezone)}.</>}</p>
      <Async query={current} skeleton={<Skeleton height="12rem" label="Loading quota" />}>
        {(c) => (c.data?.length || liveRows.length ? <Live current={c.data ?? []} live={liveRows} tz={timezone} now={now} /> : (
          <Panel>
            <EmptyState icon={<CircleGauge size={20} />} title="No quota snapshots collected">
              <p>{c.reason ?? 'No harness has reported its limits yet. T3 Code checks each harness every few minutes, Runtrace checks the ones T3 does not, Codex reports them with every turn, and Claude Code keeps its latest reading on this machine.'}</p>
            </EmptyState>
          </Panel>
        ))}
      </Async>

      <div className="wide-row quota-wide">
      <Panel
        className="wide-lead"
        title="Left over time"
        hint="Each line is how much of a limit was left. Hatched spans have no readings; expand their gap details for times and recorded sleep. Red marks are moments a limit refused work."
        action={
          <div className="segmented-mini" role="group" aria-label="Days shown">
            {[3, 7, 14, 30].map((d) => <button key={d} type="button" aria-pressed={days === d} onClick={() => setDays(d)}>{d}d</button>)}
          </div>
        }
      >
        <Async query={samples} skeleton={<Skeleton height="12rem" label="Loading quota history" />} isEmpty={(s) => !s.data?.length} compact empty={<p className="fine">No readings in this time.</p>}>
          {(s) => <Tracks samples={s.data ?? []} hits={resets.data?.data ?? []} windows={windows.data?.data ?? []} since={Date.parse(since)} until={now} tz={timezone} labels={labels} />}
        </Async>
      </Panel>

      <div className="quota-history">
        <Panel title="Past windows" hint="Windows that have reset, and what was left at the reset. Running windows are in the cards above. Complete means readings no more than 20 minutes apart covered the whole window; partial means more may have been used between readings.">
          <Async query={windows} skeleton={<Skeleton height="6rem" label="Loading windows" />} compact>
            {(w) => { const ended = (w.data ?? []).filter((r) => r.ended !== false); return ended.length ? <WindowTable rows={ended} tz={timezone} labels={labels} /> : <p className="fine">{w.data?.length ? 'No window has reset yet; the running ones are in the cards above.' : <>None recorded. <Unknown label="Unavailable" why={w.reason} /></>}</p>; }}
          </Async>
        </Panel>
        <Panel title="Limits reached" hint="When a harness refused work because a limit ran out, and how long it waited for the reset.">
          <Async query={resets} skeleton={<Skeleton height="6rem" label="Loading limits reached" />} compact>
            {(r) => (r.data?.length ? <HitList rows={r.data} tz={timezone} labels={labels} /> : <p className="fine">No limit ran out in what was recorded.</p>)}
          </Async>
        </Panel>
      </div>
      </div>
    </>
  );
}

/** A time of day, with the weekday when it is not today, in the display timezone. */
function useClockText(tz: string, now: number) {
  return useMemo(() => {
    const hm = new Intl.DateTimeFormat('en-GB', { timeZone: tz, hour: '2-digit', minute: '2-digit', hourCycle: 'h23' });
    const dayOf = new Intl.DateTimeFormat('en-GB', { timeZone: tz, year: 'numeric', month: '2-digit', day: '2-digit' });
    const wd = new Intl.DateTimeFormat('en-GB', { timeZone: tz, weekday: 'short' });
    const today = dayOf.format(new Date(now));
    return (t: number) => (dayOf.format(new Date(t)) === today ? hm.format(new Date(t)) : `${wd.format(new Date(t))} ${hm.format(new Date(t))}`);
  }, [tz, now]);
}

function Live({ current, live, tz, now }: { current: Row[]; live: Row[]; tz: string; now: number }) {
  const { cards, silent } = useMemo(() => quotaCards(current, live, quotaHarness), [current, live]);
  const clock = useClockText(tz, now);
  // One answer to "am I about to run out?": limits with little left, or ones the service forecasts to run out before they reset.
  const risks = cards.flatMap((card) => card.windows.flatMap((w) => {
    if (w.used === null || (w.resetAt !== null && w.resetAt <= now)) return [];
    const name = <b>{harnessName(card.harness)} · {windowLabel(w.window, w.label)}</b>;
    const key = `${card.key}|${w.window}`;
    const left = leftOf(w.used);
    if (left <= QUOTA_LOW) return [{ key, text: <>{name}: {left <= 0 ? 'nothing' : pct(left)} left{w.resetAt !== null ? <>, resets in {fmtDuration(w.resetAt - now)}</> : null}</> }];
    if (warns(w.forecast, now)) return [{ key, text: <>{name}: at this pace you hit the limit at {clock(w.forecast.limitHitAt)}{w.resetAt !== null ? <>, {fmtDuration(w.resetAt - w.forecast.limitHitAt)} before it resets</> : null} <span className="quota-pace-basis">(forecast)</span></> }];
    return [];
  }));
  const known = cards.some((card) => card.windows.some((w) => w.used !== null));
  const anyForecast = cards.some((card) => card.windows.some((w) => w.forecast !== null));
  return (
    <>
      {risks.length ? (
        <div className="quota-summary" data-risk="true" role="status">
          <TriangleAlert size={15} aria-hidden="true" />
          <ul>{risks.map((r) => <li key={r.key}>{r.text}</li>)}</ul>
        </div>
      ) : known ? (
        <div className="quota-summary" role="status"><CircleCheck size={15} aria-hidden="true" /><span>Every limit has more than {QUOTA_LOW}% left{anyForecast ? ', and none is forecast to run out before it resets' : ''}.</span></div>
      ) : null}
      <div className="quota-cards">
        {[...cards].sort((x, y) => Number(risks.some((r) => r.key.startsWith(`${y.key}|`))) - Number(risks.some((r) => r.key.startsWith(`${x.key}|`)))).map((card) => <LiveCard key={card.key} card={card} clock={clock} tz={tz} now={now} />)}
      </div>
      {silent.length ? <Silent rows={silent} /> : null}
      {!live.length && <p className="fine quota-missing">No live check was found on this machine, so only what Codex and Claude Code record themselves is shown.</p>}
      <div className="split split-even quota-ahead">
        <KeepGoingPanel cards={cards} now={now} clock={clock} />
        <BudgetCard />
      </div>
    </>
  );
}

const bandText = (p: { left: number; low: number; high: number }) => `${pct(p.left)} left (${pct(p.low)}–${pct(p.high)})`;
/** How far a faster or slower pace moves a limit time: ±N minutes, or open-ended when the slower pace lasts to the reset. */
const giveText = (k: KeepGoing) => (k.kind !== 'hit' ? '' : k.give !== null ? ` (±${Math.round(k.give / 60_000)} min)` : k.earliest !== null ? ', or later at a slower pace' : '');
const usedText = (v: number) => pct(Math.min(100, Math.max(0, v)));

/**
 * "If you keep going like this": per running window, where the service's forecast puts it at the reset, with the band,
 * and when it backs a crossing, about when the limit is hit. A time is shown as approximate with how far it could move.
 */
function KeepGoingPanel({ cards, now, clock }: { cards: QuotaCard[]; now: number; clock: (t: number) => string }) {
  const rows = cards.flatMap((card) => card.windows
    .filter((w) => w.used !== null && !(w.resetAt !== null && w.resetAt <= now) && !(w.used === 0 && w.resetAt === null))
    .map((w) => ({ key: `${card.key}|${w.window}`, card, w, k: keepGoing(w.forecast, w.used, now) })));
  // Windows heading for the limit first, then the fullest.
  const order = (k: KeepGoing) => (k.kind === 'reached' ? 0 : k.kind === 'hit' ? 1 : k.kind === 'maybe' ? 2 : k.kind === 'lasts' ? 3 : 4);
  rows.sort((a, b) => order(a.k) - order(b.k) || (b.w.used ?? 0) - (a.w.used ?? 0));
  return (
    <Panel title="If you keep going like this" className="keep-panel" hint="Each window's recent pace carried to its reset, from the service's forecast. The range is a heuristic band of faster and slower paces, not a guarantee. Measured so far, the one-hour projection lands within 5 points about 60–68% of the time, and the exact limit time is often off, so times are approximate.">
      {rows.length === 0 ? <p className="fine">No running window has a reading to project.</p> : (
        <ul className="keep-list">
          {rows.map(({ key, card, w, k }) => <KeepRow key={key} name={`${harnessName(card.harness)} · ${windowLabel(w.window, w.label)}`} used={w.used ?? 0} resetAt={w.resetAt} k={k} f={w.forecast} now={now} clock={clock} />)}
        </ul>
      )}
    </Panel>
  );
}

function KeepRow({ name, used, resetAt, k, f, now, clock }: { name: string; used: number; resetAt: number | null; k: KeepGoing; f: Forecast | null; now: number; clock: (t: number) => string }) {
  const p: ForecastPoint | null = k.kind === 'hit' || k.kind === 'maybe' || k.kind === 'lasts' ? k.projected : null;
  // Where the bar ends: the pace carried to the reset when there is one, else the forecast at the reset.
  const at = k.kind === 'lasts' && k.pace !== null ? k.pace : p?.used ?? null;
  const reach = k.kind === 'hit' || k.kind === 'reached' ? 100 : at;
  const lowHigh = p ? [Math.min(p.lower, p.upper), Math.max(p.lower, p.upper)] : null;
  const label = `${name}: ${usedText(used)} used now${reach !== null && k.kind !== 'reached' ? `, about ${usedText(reach)} at the reset if the pace holds` : ''}${lowHigh ? ` (range ${usedText(lowHigh[0])} to ${usedText(lowHigh[1])})` : ''}`;
  const in1h = f?.at1h && (resetAt === null || f.at1h.at < resetAt) ? f.at1h : null;
  return (
    <li className="keep-row" data-kind={k.kind}>
      <div className="keep-head"><b>{name}</b><span className="fine">{usedText(used)} used now{resetAt !== null && <> · resets {clock(resetAt)}</>}</span></div>
      <div className="keep-bar" role="img" aria-label={label}>
        <span className="keep-now" style={{ inlineSize: `${Math.min(100, Math.max(0, used))}%` }} />
        {reach !== null && reach > used && <span className="keep-proj" style={{ insetInlineStart: `${Math.min(100, Math.max(0, used))}%`, inlineSize: `${Math.min(100, reach) - Math.min(100, Math.max(0, used))}%` }} />}
        {lowHigh && <i className="keep-band" style={{ insetInlineStart: `${Math.min(100, lowHigh[0])}%`, inlineSize: `${Math.max(0.8, Math.min(100, lowHigh[1]) - Math.min(100, lowHigh[0]))}%` }} />}
      </div>
      <p className="keep-text">
        {k.kind === 'none' ? <Unknown label="No forecast" why="The service has too few recent readings of this window to project it, so nothing is said about the reset." />
          : k.kind === 'reached' ? <>The limit is reached{resetAt !== null ? <>; it resets at {clock(resetAt)}</> : null}.</>
          : k.kind === 'hit' ? <><TriangleAlert size={12} aria-hidden="true" />At this pace you hit the limit at about <b>{clock(k.at)}</b>{giveText(k)}{resetAt !== null && <>, roughly {fmtDuration(resetAt - k.at)} before the reset</>}.</>
          : k.kind === 'maybe' ? <>Could reach the limit around {clock(k.at)}, but recent use is too uneven to warn.</>
          : at !== null ? <>About <b>{usedText(at)}</b> used at the reset{lowHigh ? <> <span className="quota-band-text">(range {usedText(lowHigh[0])}–{usedText(lowHigh[1])})</span></> : null}, so it lasts until the reset.</>
          : <>Lasts until the reset at the recent pace.</>}
        {k.kind !== 'none' && <span className="quota-pace-basis"> · forecast</span>}
      </p>
      {in1h && k.kind !== 'none' && k.kind !== 'reached' && <p className="fine keep-1h">In an hour about {usedText(in1h.used)} used ({usedText(Math.min(in1h.lower, in1h.upper))}–{usedText(Math.max(in1h.lower, in1h.upper))}).</p>}
    </li>
  );
}

/**
 * The service's forecast for one window, in one line: a warning it stands behind, what would be left at the reset with
 * its band, or that there is no forecast. Always labelled a forecast, never a reading.
 */
function ForecastLine({ f, now, clock, resetAt, tz }: { f: Forecast | null; now: number; clock: (t: number) => string; resetAt: number | null; tz: string }) {
  if (!f) return <p className="fine quota-pace" data-none="true"><Unknown label="No forecast" why="The service has too few recent readings of this window to project it." /></p>;
  const basis = `Forecast at ${fmtDateTime(iso(f.asOf), tz)} from ${f.samples ?? 'an unknown number of'} readings${f.historicalWindows ? ` and ${f.historicalWindows} past ${f.historicalWindows === 1 ? 'window' : 'windows'}` : ''}. The range is a heuristic band of plausible paces, not a guarantee.`;
  const end = f.atReset?.at ?? Infinity;
  const later = [f.at1h && f.at1h.at < end ? `In 1 h ${bandText(leftBand(f.at1h))}.` : null, f.at3h && f.at3h.at < end ? `In 3 h ${bandText(leftBand(f.at3h))}.` : null].filter(Boolean).join(' ');
  if (warns(f, now)) {
    return (
      <p className="fine quota-pace" data-soon="true" title={basis}>
        <TriangleAlert size={12} aria-hidden="true" />
        <span>At this pace you hit the limit at about <span className="quota-pace-time">{clock(f.limitHitAt)}</span>{giveText(keepGoing(f, null, now))}{resetAt !== null && <>, {fmtDuration(resetAt - f.limitHitAt)} before the reset</>}</span>
        <span className="quota-pace-basis"> · forecast</span>
      </p>
    );
  }
  const at = f.atReset ? leftBand(f.atReset) : null;
  return (
    <p className="fine quota-pace" title={later ? `${basis} ${later}` : basis}>
      <TrendingDown size={12} aria-hidden="true" />
      <span>
        {f.limitHitAt !== null && f.limitHitAt > now ? <>Could reach the limit around {clock(f.limitHitAt)}; too little sustained use to warn</>
          : at ? <>At the reset about <b>{pct(at.left)}</b> left <span className="quota-band-text">({pct(at.low)}–{pct(at.high)})</span></>
          : 'Lasts until the reset'}
      </span>
      <span className="quota-pace-basis"> · forecast</span>
    </p>
  );
}

function LiveCard({ card, clock, tz, now }: { card: QuotaCard; clock: (t: number) => string; tz: string; now: number }) {
  const name = harnessName(card.harness);
  const Icon = providerIcon(harnessFamily(card.harness));
  const fresh = freshness(card.checkedAt, now);
  const who = card.checkedBy === 'runtrace' ? 'Runtrace' : 'T3 Code';
  const day = new Intl.DateTimeFormat('en-GB', { timeZone: tz, day: 'numeric', month: 'short' });
  return (
    <section className="panel quota-card" aria-label={`${name} quota`}>
      <header className="quota-head">
        <Icon size={16} aria-hidden="true" />
        <h2>{name}</h2>
        {card.plan && <span className="tag">{card.plan}</span>}
        {card.checkedAt !== null && (
          <span className="quota-fresh" data-state={fresh} title={`${who} last asked ${name} for its limits at ${fmtDateTime(iso(card.checkedAt), tz)}.`}>
            <i aria-hidden="true" />{fresh === 'stale' ? 'not checked since ' : 'checked '}{fmtRelative(iso(card.checkedAt), now)}{card.checkedBy === 'runtrace' && ' by Runtrace'}
          </span>
        )}
      </header>
      {card.windows.map((w) => {
        const label = windowLabel(w.window, w.label);
        const passed = w.resetAt !== null && w.resetAt <= now;
        const left = passed || w.used === null ? null : leftOf(w.used);
        const low = left !== null && left <= QUOTA_LOW;
        const band = !passed && left !== null && w.forecast?.atReset ? leftBand(w.forecast.atReset) : null;
        const unused = left === 100 && w.resetAt === null;
        return (
          <div key={w.window} className="quota-window" data-passed={passed ? 'true' : undefined} data-low={low ? 'true' : undefined} data-empty={left !== null && left <= 0 ? 'true' : undefined}>
            <div className="quota-line">
              <span className="quota-name">{low && <TriangleAlert size={13} aria-hidden="true" className="quota-high-icon" />}{label}{low && <span className="sr-only"> (little left)</span>}</span>
              <b>{passed ? <Unknown label="Reset" why="This limit has reset since the last check, so what is left now is unknown until the next one." /> : left === null ? <Unknown label="Unknown" /> : <>{pct(left)} <small>left</small></>}</b>
            </div>
            <div className="quota-meter" role="img" aria-label={passed ? 'Reset since the last check' : left === null ? 'Unknown' : `${pct(left)} left${band ? `, forecast ${bandText(band)} at the reset` : ''}`} title={w.used !== null && !passed ? `${pct(Math.max(0, w.used))} used` : undefined}>
              {left !== null && <span style={{ inlineSize: `${left}%` }} />}
              {/* Where the forecast puts what is left at the reset: a band, because it is a range, not a reading. */}
              {band && <i className="quota-band" style={{ insetInlineStart: `${band.low}%`, inlineSize: `${Math.max(0.8, band.high - band.low)}%` }} />}
            </div>
            <p className="fine quota-reset">
              {passed && w.resetAt !== null ? `Reset ${fmtDateTime(iso(w.resetAt), tz)}, not checked since`
                : unused ? 'Not used yet, so no reset is running'
                : w.resetAt !== null ? <>Resets in <b>{fmtDuration(w.resetAt - now)}</b> <span className="quota-at">· {clock(w.resetAt)}</span></>
                : null}
            </p>
            {!passed && left !== null && !unused && <ForecastLine f={w.forecast} now={now} clock={clock} resetAt={w.resetAt} tz={tz} />}
            {/* The check already says when; a window read at another time, such as by Codex mid-turn, says its own. */}
            {w.readAt !== null && w.readAt !== card.checkedAt && w.readAt <= now && <p className="fine quota-sampled">Read {fmtRelative(iso(w.readAt), now)}</p>}
          </div>
        );
      })}
      {card.credits && (card.credits.available ?? 0) > 0 && (
        <div className="quota-credits">
          <p className="fine"><RotateCcw size={12} aria-hidden="true" /><b>{card.credits.available} reset credit{card.credits.available === 1 ? '' : 's'}</b>{card.credits.nextExpiresAt !== null && <> · next expires {day.format(new Date(card.credits.nextExpiresAt))}</>}</p>
          {card.credits.options.length > 0 && (
            <ul>{card.credits.options.map((o) => (
              <li key={o.label} title={o.description ?? undefined}>{o.label}{o.available !== null && <> ×{o.available}</>}{o.expiresAt !== null && <span className="fine"> · until {day.format(new Date(o.expiresAt))}</span>}{o.description && <span className="sr-only">: {o.description}</span>}</li>
            ))}</ul>
          )}
        </div>
      )}
    </section>
  );
}

/** Harnesses with no limits to show: local models have none, and some providers send no figures. */
function Silent({ rows }: { rows: SilentHarness[] }) {
  return (
    <section className="quota-silent" aria-label="Harnesses without limits">
      <h2>No limits to show</h2>
      <ul>
        {[...rows].sort((x, y) => Number(x.kind === 'local') - Number(y.kind === 'local')).map((h) => {
          const Icon = providerIcon(harnessFamily(h.harness));
          return (
            <li key={h.harness} data-kind={h.kind}>
              <Icon size={13} aria-hidden="true" />
              <b>{harnessName(h.harness)}</b>
              {h.plan && <span className="tag">{h.plan}</span>}
              {h.kind === 'local' ? <span className="tag">No limit</span> : <span className="unknown">{h.kind === 'failed' ? 'Check failed' : 'Not reported'}</span>}
              <span className="fine">{h.why}</span>
            </li>
          );
        })}
      </ul>
    </section>
  );
}

/** One track per window: how much of it was left over time. A step line, because a reading holds until the next one. */
const span = (w: string) => (/five|5h|hour|primary/i.test(w) ? 0 : 1);

function gapText(gap: Row, tz: string): string {
  const range = (g: Row) => isKnown(g.start_epoch_ms) && isKnown(g.end_epoch_ms) ? `${fmtShortDateTime(iso(g.start_epoch_ms), tz)}–${fmtShortDateTime(iso(g.end_epoch_ms), tz)}` : 'interval not reported';
  const sleep = (Array.isArray(gap.causes) ? gap.causes as Row[] : []).filter((c) => c.reason === 'observer_asleep' && c.source === 'windows_power_event').map((c) => `observer asleep ${range(c)} (recorded by Windows)`);
  return `No readings ${range(gap)}${sleep.length ? `; ${sleep.join('; ')}` : '; cause not recorded'}`;
}

function CoverageReasons({ row, tz }: { row: Row; tz: string }) {
  const gaps = Array.isArray(row.gaps) ? row.gaps as Row[] : [];
  const reasons = Array.isArray(row.coverage_reasons) ? row.coverage_reasons : [];
  const asleep = gaps.some((g) => Array.isArray(g.causes) && (g.causes as Row[]).some((c) => c.reason === 'observer_asleep'));
  return <>
    {reasons.includes('window_length_unreported') && <small className="fine quota-early">Window length not reported.</small>}
    {reasons.includes('window_still_running') && <small className="fine quota-early">Window still running.</small>}
    {gaps.length > 0 && <details className="fine quota-early"><summary>{asleep ? 'Observer asleep; ' : ''}{gaps.length} {gaps.length === 1 ? 'gap' : 'gaps'} in readings</summary><ul>{gaps.map((g, i) => <li key={i}>{gapText(g, tz)}</li>)}</ul></details>}
    {row.capture_quality === 'partial' && !gaps.length && !reasons.length && <small className="fine quota-early">Detailed coverage not reported.</small>}
  </>;
}

function Tracks({ samples, hits, windows, since: asked, until, tz, labels }: { samples: Row[]; hits: Row[]; windows: Row[]; since: number; until: number; tz: string; labels: Labels }) {
  const tracks = useMemo(() => {
    const m = new Map<string, { provider: string; window: string; points: QuotaReading[]; resetAt: number | null; lastAt: number }>();
    for (const s of samples) {
      const t = Date.parse(String(s.sampled_at)); const v = s.used_percentage;
      if (!Number.isFinite(t) || !isKnown(v)) continue;
      const key = `${s.provider}|${s.window}`;
      const e = m.get(key) ?? { provider: String(s.provider), window: String(s.window), points: [], resetAt: null, lastAt: -Infinity };
      const resetAt = typeof s.reset_at === 'string' ? Date.parse(s.reset_at) : NaN;
      e.points.push({ at: t, used: v, resetAt: Number.isFinite(resetAt) ? resetAt : null });
      if (t >= e.lastAt) { e.lastAt = t; const rs = typeof s.reset_at === 'string' ? Date.parse(s.reset_at) : NaN; e.resetAt = Number.isFinite(rs) ? rs : null; }
      m.set(key, e);
    }
    // Short windows first, then weekly ones, so lines of the same rhythm sit together.
    return [...m.values()].map((e) => ({ ...e, points: e.points.sort((a, b) => a.at - b.at) })).sort((x, y) => span(x.window) - span(y.window) || x.provider.localeCompare(y.provider));
  }, [samples]);
  // The axis starts at the first reading, so days before anything was read do not take most of the width.
  const firstRead = Math.min(...tracks.flatMap((t) => (t.points.length ? [t.points[0].at] : [])));
  const since = Number.isFinite(firstRead) ? Math.max(asked, firstRead - (until - firstRead) * 0.02) : asked;
  const W = 1000; const H = 64;
  const x = (t: number) => ((t - since) / Math.max(1, until - since)) * W;
  const y = (v: number) => H - (Math.min(100, Math.max(0, v)) / 100) * (H - 4) - 2;
  const fmtDay = new Intl.DateTimeFormat('en-GB', { timeZone: tz, day: 'numeric', month: 'short' });
  const ticks = Array.from({ length: 5 }, (_, i) => since + ((until - since) * i) / 4);
  return (
    <div className="quota-tracks">
      <svg width="0" height="0" aria-hidden="true" style={{ position: 'absolute' }}><defs><pattern id="quota-hatch" width="6" height="6" patternUnits="userSpaceOnUse" patternTransform="rotate(135)"><rect width="1.2" height="6" fill="oklch(0.55 0 none / 0.55)" /></pattern></defs></svg>
      {tracks.map((tr) => {
        // A 5-hour window is drawn over its last day, so its saw-tooth is readable instead of a sliver at the edge.
        const short = span(tr.window) === 0 && until - since > 2 * 86_400_000;
        const from = short ? until - 86_400_000 : since;
        const x = (t: number) => Math.max(0, ((t - from) / Math.max(1, until - from)) * W);
        const geometry = quotaTrack(tr.points, from, until);
        const d = geometry.segments.map((s) => s.map((p, i) => i === 0 ? `M${x(p.at).toFixed(1)} ${y(leftOf(p.used)).toFixed(1)}` : `H${x(p.at).toFixed(1)}V${y(leftOf(p.used)).toFixed(1)}`).join('')).join('');
        const knownGaps = windows.filter((w) => w.provider === tr.provider && w.window === tr.window).flatMap((w) => Array.isArray(w.gaps) ? w.gaps as Row[] : []);
        const describeGap = (gap: { start_epoch_ms: number; end_epoch_ms: number }) => gapText({ ...gap, causes: knownGaps.filter((g) => Number(g.start_epoch_ms) < gap.end_epoch_ms && Number(g.end_epoch_ms) > gap.start_epoch_ms).flatMap((g) => Array.isArray(g.causes) ? g.causes : []) }, tz);
        const marks = hits.filter((h) => h.provider === tr.provider && h.window === tr.window).map((h) => Date.parse(String(h.first_hit_at))).filter((t) => t >= since && t <= until);
        const last = tr.points[tr.points.length - 1];
        const label = `${agentName(tr.provider)} · ${labelOf(labels, tr.provider, tr.window)}`;
        const reset = tr.resetAt !== null && tr.resetAt <= until;
        return (
          <div key={`${tr.provider}|${tr.window}`} className="quota-track">
            <span className="quota-track-name"><i style={{ background: colorOf(tr.provider) }} />{label}{short && <small className="fine quota-track-span">last 24 h</small>}</span>
            <svg viewBox={`0 0 ${W} ${H}`} preserveAspectRatio="none" role="img" aria-label={`${label}, ${tr.points.length} readings${last ? `, last ${pct(leftOf(last.used))} left` : ''}${geometry.gaps.length ? `, ${geometry.gaps.length} gaps in readings` : ''}${marks.length ? `, ran out ${marks.length} times` : ''}`}>
              {/* Before the first reading nothing is known, which is hatched rather than blank. */}
              {geometry.gaps.map((g, i) => <rect key={i} x={x(g.start_epoch_ms)} y="0" width={Math.max(0, x(g.end_epoch_ms) - x(g.start_epoch_ms))} height={H} className="quota-before" fill="url(#quota-hatch)"><title>{describeGap(g)}</title></rect>)}
              <line x1="0" x2={W} y1={y(0)} y2={y(0)} className="quota-full" />
              <line x1="0" x2={W} y1={y(50)} y2={y(50)} className="quota-half" vectorEffect="non-scaling-stroke"><title>50% left</title></line>
              <path d={d} className="quota-path" style={{ stroke: colorOf(tr.provider) }} vectorEffect="non-scaling-stroke" />
              {geometry.segments.filter((s) => s.length === 1).map((s, i) => <circle key={i} cx={x(s[0].at)} cy={y(leftOf(s[0].used))} r="2" fill={colorOf(tr.provider)} />)}
              {marks.map((t) => <line key={t} x1={x(t)} x2={x(t)} y1="0" y2={H} className="quota-hit" vectorEffect="non-scaling-stroke"><title>Ran out {fmtDateTime(new Date(t).toISOString(), tz)}</title></line>)}
            </svg>
            {/* After its reset the last reading no longer says what is left now. */}
            <span className="quota-track-last" title={reset ? 'Reset since the last reading, so what is left now is unknown' : last ? `${pct(leftOf(last.used))} left at ${fmtDateTime(iso(last.at), tz)}` : undefined}>{reset ? <span className="fine">reset</span> : last ? <>{pct(leftOf(last.used))}<small>{until - last.at > MAX_QUOTA_GAP ? ' last reading' : ' left'}</small></> : '–'}</span>
            {short && <span className="quota-track-axis" aria-hidden="true"><span>−24 h</span><span>−12 h</span><span>now</span></span>}
            {!!geometry.gaps.length && <details className="quota-track-note fine"><summary>{geometry.gaps.length} gaps in readings</summary><ul>{geometry.gaps.map((g, i) => <li key={i}>{describeGap(g)}</li>)}</ul></details>}
            {tr.points.length === 1 && <span className="quota-track-note fine">Collecting since {fmtDateTime(iso(tr.points[0].at), tz)}.</span>}
          </div>
        );
      })}
      <div className="quota-axis" aria-hidden="true">{ticks.map((t) => <span key={t}>{fmtDay.format(new Date(t))}</span>)}</div>
    </div>
  );
}

const WINDOWS_SHOWN = 6;

function WindowTable({ rows: all, tz, labels }: { rows: Row[]; tz: string; labels: Labels }) {
  const [open, setOpen] = useState(false);
  const rows = open ? all : all.slice(0, WINDOWS_SHOWN);
  // A coverage that is the same on every row is said once, not repeated in a column.
  const qualities = new Set(all.map((r) => String(r.capture_quality ?? 'partial')));
  const oneQuality = qualities.size === 1 ? [...qualities][0] : null;
  return (
    <>
    <p className="fine quota-one">≤ is the last reading before the reset; less may have been left.{oneQuality && <> Coverage of every window: <QualityBadge quality={oneQuality} /></>}</p>
    <div className="table-scroll quota-table card-table" tabIndex={0} role="region" aria-label="Past quota windows">
      <table>
        <thead><tr><th scope="col">Harness</th><th scope="col">Reset</th><th scope="col">Left at reset</th>{!oneQuality && <th scope="col">Coverage</th>}</tr></thead>
        <tbody>{rows.map((r, i) => {
          // Readings are samples, so the last one before the reset is the least that was used: at most this much was left.
          const left = r.ended === false
            ? (isKnown(r.peak_used_percentage) ? leftOf(r.peak_used_percentage) : null)
            : (isKnown(r.unused_percentage_before_reset) ? r.unused_percentage_before_reset : null);
          return (
            <tr key={i}>
              <td><span className="quota-who"><i style={{ background: colorOf(r.provider) }} />{agentName(r.provider)}</span><small className="fine quota-early">{labelOf(labels, r.provider, r.window)}</small><CoverageReasons row={r} tz={tz} /></td>
              <td data-label="Reset">{fmtShortDateTime(r.reset_at, tz)}{typeof r.ended_early_at === 'string' && <small className="fine quota-early">ended early {fmtDateTime(r.ended_early_at, tz)}</small>}</td>
              <td data-label="Left at reset" title={r.ended === false ? 'Still running: at most this much is left, from the latest reading.' : 'From the last reading before the reset. Less may have been left.'}>
                {left === null ? <Unknown label="Unknown" /> : (
                  <span className="left-cell">
                    <span className="left-track" aria-hidden="true"><span style={{ inlineSize: `${Math.max(0, Math.min(100, left))}%` }} /></span>
                    <b>{left > 0 ? '≤ ' : ''}{pct(left, left > 0 && left < 10 ? 1 : 0)}</b>
                  </span>
                )}
                {r.ended === false && <small className="fine quota-early">still running</small>}
              </td>
              {!oneQuality && <td data-label="Coverage"><QualityBadge quality={String(r.capture_quality ?? 'partial')} /></td>}
            </tr>
          );
        })}</tbody>
      </table>
    </div>
    {all.length > WINDOWS_SHOWN && <button type="button" className="btn btn-quiet fold-btn" aria-expanded={open} onClick={() => setOpen((v) => !v)}>{open ? 'Show fewer' : `Show all ${all.length} windows`}</button>}
    </>
  );
}

function HitList({ rows, tz, labels }: { rows: Row[]; tz: string; labels: Labels }) {
  return (
    <ul className="quota-hits">
      {rows.slice(0, 40).map((r, i) => {
        const first = Date.parse(String(r.first_hit_at)); const reset = Date.parse(String(r.reset_at));
        return (
          <li key={i}>
            <OctagonAlert size={14} aria-hidden="true" className="quota-hit-icon" />
            <span><b>{agentName(r.provider)}</b> {labelOf(labels, r.provider, r.window).toLowerCase()} ran out · {fmtDateTime(r.first_hit_at, tz)}</span>
            <span className="fine">{Number(r.hits) > 1 ? `${r.hits} refusals · ` : ''}{Number.isFinite(reset) && Number.isFinite(first) && reset > first ? `waited ${fmtDuration(reset - first)}` : 'reset not recorded'}</span>
          </li>
        );
      })}
    </ul>
  );
}
