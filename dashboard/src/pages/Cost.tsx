import { useMemo } from 'react';
import { ChevronRight, ExternalLink } from 'lucide-react';
import { StackedDays } from '../components/bars';
import { DataTable, type Column } from '../components/DataTable';
import { ModelName } from '../components/model';
import { AppLink, Async, ChartPanel, DisclosurePanel, NotLoaded, NotYetPage, PageHeader, Panel, plural, RankedBars, ShareStrip, Skeleton, SkeletonRows, Stat, StatRow, Unknown } from '../components/ui';
import { stackByDay } from '../lib/analytics';
import { COST_PARTS, COST_STATUS, fmtUsd, isLowerBound, readTotals, type CostTotals } from '../lib/cost';
import { useCostCoverage, useCostOverview, useFilters, useHourly, useModels, useModelSlots, usePrices, useProjects, useThreads, useUsage } from '../lib/data';
import { isFuture } from '../lib/filters';
import { fmtInt, fmtPct, repairText } from '../lib/format';
import { seriesColor } from '../lib/modelColors';
import { useSettings } from '../lib/settings';
import { useUrl } from '../lib/url';
import { PartsStrip, SCOPE_NOTE, Usd } from '../components/cost';

export default function Cost() {
  const { hrefPage } = useUrl();
  const { timezone } = useSettings();
  const f = useFilters();
  const overview = useCostOverview(f);
  const coverage = useCostCoverage(f);
  const models = useModels(f);
  const hourly = useHourly(f);
  const projects = useUsage('projects', f);
  const projectList = useProjects();
  const threads = useThreads(f);
  const prices = usePrices();
  const slots = useModelSlots();

  const total = useMemo(() => (overview.data ? readTotals(overview.data) : null), [overview.data]);
  const modelRows = useMemo(() => (models.data ?? []).map((m) => ({ model: m.model, t: readTotals(m as unknown as Record<string, unknown>), tokens: m.total_tokens ?? null })).filter((m) => m.t.turns > 0).sort((a, b) => (b.t.usd ?? -1) - (a.t.usd ?? -1)), [models.data]);
  const days = useMemo(() => {
    const rows = (hourly.data ?? []).flatMap((h) => COST_PARTS.map((p) => ({ hour: h.hour, part: p.key, usd: Number((h as unknown as Record<string, unknown>)[p.field] ?? 0) || 0 })));
    return stackByDay(rows, (r) => r.hour, (r) => r.part, timezone, (r) => r.usd);
  }, [hourly.data, timezone]);
  const projectName = (id: string) => {
    const p = projectList.data?.find((r) => r.source_id === id);
    return p ? repairText(String(p.data?.name ?? id)) : id;
  };
  const projectRows = useMemo(() => (projects.data ?? []).map((p) => ({ id: p.identity, t: readTotals(p as unknown as Record<string, unknown>) })).filter((p) => p.t.turns > 0).sort((a, b) => (b.t.usd ?? -1) - (a.t.usd ?? -1)), [projects.data]);
  // Threads carry their own cost in the list view, over their whole life, so the most expensive can be opened.
  const topThreads = useMemo(() => {
    const raw = threads.data?.rows ?? [];
    return raw.map((t) => ({ t, cost: readTotals(t.cost) })).filter((x) => x.cost.usd !== null && x.cost.usd > 0).sort((a, b) => (b.cost.usd ?? 0) - (a.cost.usd ?? 0)).slice(0, 10);
  }, [threads.data]);

  const statuses = coverage.data ?? [];
  const covered = total?.turns ?? 0;
  const pricedCount = total ? total.priced + total.estimated + total.local : 0;
  const blocks = statuses.reduce((n, s) => n + (s.session_log_blocks ?? 0), 0);
  const providerRows = statuses.map((s) => ({ ...s, count: s.count - (s.session_log_blocks ?? 0) }));
  const coverageTurns = providerRows.reduce((n, s) => n + s.count, 0);
  const jump = (id: string) => {
    const section = document.getElementById(id);
    if (!section) return;
    if (section instanceof HTMLDetailsElement) section.open = true;
    section.querySelector<HTMLElement>('summary, h2')?.focus({ preventScroll: true });
    section.scrollIntoView({ block: 'start' });
  };
  const topModel = modelRows.find((m) => m.t.usd !== null);
  const cacheUsd = total ? (total.parts.cached ?? 0) + (total.parts.write ?? 0) : 0;

  if (isFuture(f)) return <NotYetPage title="Cost" />;

  const sources = [...new Map((prices.data?.rates ?? []).filter((r) => r.source).map((r) => [new URL(r.source!).origin + new URL(r.source!).pathname, r])).values()];
  const retrieved = [...new Set((prices.data?.rates ?? []).map((r) => r.retrieved_at).filter(Boolean))].sort().at(-1);

  return (
    <>
      <PageHeader
        title="Cost"
        lead={total?.usd !== null && total ? <>{isLowerBound(total) ? 'At least ' : ''}{fmtUsd(total.usd!)} at API list prices{topModel && total.usd ? <>; {topModel.model ?? 'turns with no model'} took {fmtPct((topModel.t.usd ?? 0) / total.usd!)}</> : null}. {total.unpriced ? `${plural(total.unpriced, 'turn')} could not be priced.` : 'Every turn in view was priced.'}</> : 'What the recorded tokens would cost at public API list prices.'}
      />
      <div className="cost-jumps">
        <button className="link-btn" onClick={() => jump('pricing-coverage')}>Pricing coverage ↓</button>
        <button className="link-btn" onClick={() => jump('price-catalog')}>Price catalog ↓</button>
      </div>
      <StatRow label="Cost summary">
        <Stat label="Estimated cost" value={overview.isError ? <NotLoaded /> : overview.isPending ? '…' : total ? <Usd t={total} /> : <Unknown label="No turns" />} sub="At API list prices" />
        <Stat label="Turns priced" value={overview.isError ? <NotLoaded /> : overview.isPending ? '…' : covered ? fmtPct(pricedCount / covered) : <Unknown label="No turns" />} sub={covered ? `${fmtInt(pricedCount)} of ${fmtInt(covered)} provider turns` : undefined} />
        <Stat label="Cache reads and writes" value={overview.isError ? <NotLoaded /> : overview.isPending ? '…' : total?.usd ? fmtPct(cacheUsd / total.usd) : <Unknown label="Not priced" />} sub={total?.usd ? `${fmtUsd(cacheUsd)} of the cost` : undefined} />
        <Stat label="Per priced turn" value={overview.isError ? <NotLoaded /> : overview.isPending ? '…' : total && total.usd !== null && total.priced + total.estimated + total.local ? fmtUsd(total.usd / (total.priced + total.estimated + total.local)) : <Unknown label="Not priced" />} sub="Mean, priced turns only" />
      </StatRow>

      <Panel title="Where the cost went" hint={`Input is fresh prompt tokens. Cache reads and writes are priced at their own rates. Reasoning is billed at the output rate and shown apart from visible output. ${SCOPE_NOTE}`}>
        {/* Reserved height, so the panels below do not move when the totals arrive. */}
        <div className="cost-parts">
          {overview.isError ? <NotLoaded /> : overview.isPending ? <Skeleton height="3.2rem" label="Loading cost parts" /> : total?.usd ? <PartsStrip t={total} label="Cost by token type" /> : <p className="fine">No turn in this scope could be priced.</p>}
        </div>
      </Panel>

      <ChartPanel
        title="Cost per day"
        hint="Each bar is a local day, split by token type. Turns that could not be priced are not in the bars; the coverage below says how many there are."
        chart={<Async query={hourly} skeleton={<Skeleton height="15rem" label="Loading cost per day" />} isEmpty={() => !days.length}>{() => <StackedDays rows={days} series={COST_PARTS.map((p) => ({ key: p.key, label: p.label, color: p.color }))} height={240} format={fmtUsd} />}</Async>}
        table={<table><thead><tr><th scope="col">Day</th>{COST_PARTS.map((p) => <th key={p.key} scope="col" className="num">{p.label}</th>)}<th scope="col" className="num">Total</th></tr></thead><tbody>{days.map((d) => <tr key={d.day}><td>{d.label}</td>{COST_PARTS.map((p) => <td key={p.key} className="num">{fmtUsd(Number(d[p.key] ?? 0))}</td>)}<td className="num">{fmtUsd(COST_PARTS.reduce((a, p) => a + Number(d[p.key] ?? 0), 0))}</td></tr>)}</tbody></table>}
      />

      <div className="cost-body">
      <div className="cost-cols">
        <Panel title="By model" hint="Cost per model, with its share of priced turns. A model with no public rate stays listed, unpriced, so the shares add up to what was priced.">
          <Async query={models} skeleton={<SkeletonRows rows={6} label="Loading cost by model" />} isEmpty={() => !modelRows.length}>
            {() => <RankedBars label="Cost by model" items={modelRows.map((m) => ({
              key: m.model ?? 'none', label: m.model ? <ModelName model={m.model} /> : <Unknown label="No model recorded" />,
              value: m.t.usd ?? 0, display: <Usd t={m.t} />, swatch: m.model ? seriesColor(slots.get(m.model)) : undefined,
              note: <>{fmtInt(m.t.priced + m.t.estimated + m.t.local)} of {fmtInt(m.t.turns)} turns priced{m.t.estimated ? `, ${fmtInt(m.t.estimated)} estimated` : ''}</>,
            }))} />}
          </Async>
        </Panel>
        <Panel title="By project" hint="Cost per project in this window, from the same turns.">
          <Async query={projects} skeleton={<SkeletonRows rows={6} label="Loading cost by project" />} isEmpty={() => !projectRows.length}>
            {() => <RankedBars label="Cost by project" items={projectRows.map((p) => ({ key: p.id, label: projectName(p.id), value: p.t.usd ?? 0, display: <Usd t={p.t} />, href: hrefPage('Projects', { project: p.id }), note: `${fmtInt(p.t.priced + p.t.estimated + p.t.local)} of ${fmtInt(p.t.turns)} turns priced` }))} />}
          </Async>
        </Panel>
      </div>

      <Panel title="Most expensive threads" sub="Over each thread's whole life" hint="Open a thread to see which turns, tools and retries drove its cost." flush>
        <Async query={threads} skeleton={<div className="pad"><SkeletonRows rows={5} label="Loading threads" /></div>} isEmpty={() => !topThreads.length}>
          {() => <ThreadCostTable rows={topThreads} hrefOf={(id, instance) => hrefPage('Threads', { id, instance })} slots={slots} />}
        </Async>
      </Panel>

      <Panel id="pricing-coverage" title="Pricing coverage" hint="Estimated turns contribute to the cost. Unpriced turns make the total a lower bound.">
        <Async query={coverage} skeleton={<SkeletonRows rows={4} label="Loading coverage" />} isEmpty={(d) => !d.length}>
          {() => (
            <>
            {blocks > 0 && <p className="fine">Excluded {plural(blocks, 'legacy session block')} from provider turns and cost.</p>}
            {coverageTurns !== covered && overview.isSuccess
              ? <p className="fine">The breakdown covers a different set of records. Refresh to check for updated totals.</p>
              : !coverageTurns ? <p className="fine">No provider turns in this view.</p> :
            <ul className="cost-status">
              {Object.entries(COST_STATUS).map(([key, s]) => {
                const count = providerRows.find((r) => r.cost_status === key)?.count ?? 0;
                if (!count && !s.priced) return null;
                return (
                  <li key={key} data-priced={s.priced ? 'true' : undefined}>
                    <span className="cost-status-name">{s.priced ? s.label : <span className="unknown">{s.label}</span>}</span>
                    <span className="cost-status-bar" aria-hidden="true"><i style={{ inlineSize: `${coverageTurns ? (count / coverageTurns) * 100 : 0}%` }} /></span>
                    <b>{fmtInt(count)}</b>
                    <span className="fine">{s.why}</span>
                  </li>
                );
              })}
            </ul>}
            </>
          )}
        </Async>
      </Panel>
      </div>

      <DisclosurePanel id="price-catalog" title="Price catalog" sub={prices.data ? `Version ${prices.data.version ?? 'unknown'} · ${plural(prices.data.rates?.length ?? 0, 'rate')}${retrieved ? ` · retrieved ${retrieved}` : ''}` : 'Loading'}>
        <Async query={prices} skeleton={<SkeletonRows rows={3} label="Loading prices" />}>
          {(p) => (
            <div className="pad cost-catalog">
              <p className="fine">{SCOPE_NOTE} Effective dates count from midnight UTC; a turn is valued at the rate in force that day.</p>
              <ul className="cost-sources">{sources.map((r) => <li key={r.source}><a className="link" href={r.source} target="_blank" rel="noreferrer noopener">{new URL(r.source!).hostname}{new URL(r.source!).pathname}<ExternalLink size={11} aria-hidden="true" /><span className="sr-only"> (opens in a new tab)</span></a></li>)}</ul>
              <div className="table-scroll" tabIndex={0} role="region" aria-label="Price catalog">
                <table className="sticky-first">
                  <thead><tr><th scope="col">Model</th><th scope="col">From</th><th scope="col" className="num">Input</th><th scope="col" className="num">Cache read</th><th scope="col" className="num">Cache write</th><th scope="col" className="num">Output</th><th scope="col">Long context</th></tr></thead>
                  <tbody>{(p.rates ?? []).map((r, i) => {
                    const u = r.usd_per_million;
                    const cell = (v: number | null | undefined) => (typeof v === 'number' ? `$${v}` : <span className="fine">None</span>);
                    return (
                      <tr key={`${r.model}-${i}`}>
                        <td className="mono">{r.model}</td>
                        <td>{r.effective_from}</td>
                        {u ? <><td className="num">{cell(u.input)}</td><td className="num">{cell(u.cache_read)}</td><td className="num">{cell(u.cache_write)}</td><td className="num">{cell(u.output)}</td></> : <td colSpan={4}><Unknown label="No public rate" why={(r as { reason?: string }).reason} /></td>}
                        <td>{r.long_context ? `over ${fmtInt(r.long_context.min_input_tokens - 1)} input` : <span className="fine">None</span>}</td>
                      </tr>
                    );
                  })}</tbody>
                </table>
              </div>
              <p className="fine">Per million tokens, {p.currency ?? 'USD'}.</p>
            </div>
          )}
        </Async>
      </DisclosurePanel>
    </>
  );
}

type CostThread = { t: { source_id: string; instance_id: string; title: string; model: string | null }; cost: CostTotals };
function ThreadCostTable({ rows, hrefOf, slots }: { rows: CostThread[]; hrefOf: (id: string, instance: string) => string; slots: ReturnType<typeof useModelSlots> }) {
  const max = Math.max(...rows.map((r) => r.cost.usd ?? 0), 0.0001);
  const columns: Column<CostThread>[] = [
    { key: 'title', header: 'Thread', className: 'cell-title', sort: (r) => r.t.title, render: (r) => <AppLink className="row-link" href={hrefOf(r.t.source_id, r.t.instance_id)}><span>{r.t.title}</span><ChevronRight size={14} aria-hidden="true" /></AppLink> },
    { key: 'model', header: 'Model', sort: (r) => r.t.model, render: (r) => (r.t.model ? <ModelName model={r.t.model} /> : <Unknown label="Not recorded" />) },
    { key: 'cost', header: 'Cost', align: 'end', sort: (r) => r.cost.usd, csv: (r) => r.cost.usd ?? '', render: (r) => <span className="token-cell"><span className="bar-cell-track" aria-hidden="true"><span style={{ inlineSize: `${((r.cost.usd ?? 0) / max) * 100}%`, background: r.t.model ? seriesColor(slots.get(r.t.model)) : 'oklch(0.45 0 none)' }} /></span><Usd t={r.cost} /></span> },
    { key: 'priced', header: 'Turns priced', align: 'end', sort: (r) => r.cost.priced + r.cost.estimated + r.cost.local, render: (r) => `${fmtInt(r.cost.priced + r.cost.estimated + r.cost.local)} of ${fmtInt(r.cost.turns)}` },
  ];
  return <DataTable rows={rows} columns={columns} rowKey={(r) => `${r.t.instance_id}|${r.t.source_id}`} caption="Most expensive threads" defaultSort={{ key: 'cost', dir: 'desc' }} paged={false} exportName="runtrace-thread-costs" />;
}
