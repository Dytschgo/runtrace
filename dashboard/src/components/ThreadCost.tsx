import { useMemo } from 'react';
import { COST_PARTS, COST_STATUS, explainThreadCost, fmtUsd, readTotals } from '../lib/cost';
import { useCostProgress, useThreadCost } from '../lib/data';
import { awaitingEvidence } from '../lib/costProgress';
import { fmtInt, fmtShortDateTime } from '../lib/format';
import { useUrl } from '../lib/url';
import { PartsStrip, SCOPE_NOTE } from './cost';
import { AppLink, Async, Panel, SkeletonRows, Unknown } from './ui';

/**
 * "Why was this expensive?" for one thread: two sentences built from its turns, tools and runs by a fixed rule, the
 * parts the cost went to, and the turns that drove it.
 */
export function ThreadCost({ id, instance, tz }: { id: string; instance?: string; tz: string }) {
  const { hrefPage } = useUrl();
  const cost = useThreadCost(id, { instance });
  const story = useMemo(() => (cost.data ? explainThreadCost(cost.data) : null), [cost.data]);
  const totals = useMemo(() => readTotals(cost.data?.summary), [cost.data]);
  const { progress } = useCostProgress(true);
  return (
    <Panel title="Why was this expensive?" hint={`The two sentences are built from this thread's turns, tool calls and runs by a fixed rule, not written by a model. ${SCOPE_NOTE} Tool calls are not billed themselves.`}>
      <Async query={cost} skeleton={<SkeletonRows rows={3} label="Loading what this thread cost" />}>
        {() => story && (
          <div className="cost-why">
            <p className="cost-why-text">{story.text}</p>
            {totals.usd ? <PartsStrip t={totals} label="This thread's cost by token type" /> : null}
            <p className="cost-why-meta">
              <span>{fmtInt(totals.priced + totals.local)} priced</span>
              {totals.estimated > 0 && <span>{fmtInt(totals.estimated)} estimated</span>}
              {totals.unpriced > 0 && <span className="unknown">{fmtInt(totals.unpriced)} not priced</span>}
              {typeof cost.data?.summary?.price_version === 'string' && <span>Prices {cost.data.summary.price_version}</span>}
              {story.partial && <span>Turns read: the newest {fmtInt(cost.data?.data.length ?? 0)} records; the totals cover the whole thread</span>}
              <AppLink className="link" href={hrefPage('Cost')}>All costs</AppLink>
            </p>
            {story.drivers.length > 0 && (
              <div className="table-scroll" tabIndex={0} role="region" aria-label="Turns that drove the cost">
                <table className="cost-turns">
                  <thead><tr><th scope="col">Turn</th><th scope="col">Model</th><th scope="col" className="num">Cost</th><th scope="col">Mostly</th><th scope="col">Pricing</th></tr></thead>
                  <tbody>
                    {story.drivers.slice(0, 5).map((t) => (
                      <tr key={t.id}>
                        <td><time dateTime={t.at}>{fmtShortDateTime(t.at, tz)}</time>{(t.attempt ?? 1) > 1 && <span className="fine">attempt {t.attempt}</span>}</td>
                        <td className="mono">{t.model ?? <Unknown label="Not recorded" />}</td>
                        <td className="num">{t.usd === null ? <Unknown label="Not priced" /> : fmtUsd(t.usd)}</td>
                        <td>{t.part ? COST_PARTS.find((p) => p.key === t.part)?.label : <span className="fine">None</span>}</td>
                        <td title={[COST_STATUS[t.status]?.why, awaitingEvidence(progress, t.at, t.status) ? 'Its request log has not been read yet, so this may still become exact.' : ''].filter(Boolean).join(' ') || undefined}>{COST_STATUS[t.status]?.label ?? t.status}</td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            )}
          </div>
        )}
      </Async>
    </Panel>
  );
}
