import { hasTurnUsage } from '../lib/entities';
import { ModelName } from '../components/model';
import { useMemo, useState } from 'react';
import { ChevronRight, Folder } from 'lucide-react';
import { ActivityChart } from '../components/lazyCharts';
import { DataTable, type Column } from '../components/DataTable';
import { TokenFacts } from '../components/tokens';
import { AppLink, Async, ChartPanel, EmptyState, NoRecords, NotLoaded, PageHeader, Panel, plural, RankedBars, ShareStrip, Skeleton, Sparkline, SkeletonRows, Stat, StatRow, Tag, Tokens, Unknown, NotYetPage } from '../components/ui';
import { bucketActivity, stackByDay, tokensByKey, tokenSummary } from '../lib/analytics';
import { useAgents, useFilters, useHourly, useLiveTurns, useModels, useModelTurns, useOverview, useOverviews, useProjects, useThreads, useUsage } from '../lib/data';
import type { Filters } from '../lib/filters';
import { inTimeRange, isFuture } from '../lib/filters';
import { fmtCompact, fmtDateTime, fmtDay, fmtPct, fmtInt, fmtRelative, fmtShortDateTime, repairText } from '../lib/format';
import { projectColor } from '../lib/series';
import { useSettings } from '../lib/settings';
import { useUrl } from '../lib/url';

const PER_PROJECT = 24;

interface Row {
  id: string; name: string; alias: string | null; created: string;
  threads: number | null; prompts: number | null; runs: number | null; turns: number | null; tools: number | null; agents: number | null;
  tokens: number | null; share: number;
  /** Some provider turns here reported no total, so the tokens are at least this much. */
  atLeast: boolean;
  /** This project's own counts were asked for and the request failed, so its blanks are not loaded rather than not counted. */
  countsFailed: boolean;
}

export default function Projects() {
  const { hrefPage, hrefPatch } = useUrl();
  const { timezone } = useSettings();
  const f = useFilters();
  const base: Filters = { ...f, model: undefined };
  const projects = useProjects(f);
  const usage = useUsage('projects', base);
  const turns = useModelTurns({ ...base, project: undefined }, usage.isError);
  const list = useMemo(() => (projects.data ?? []).filter((p) => !f.instance || p.instance_id === f.instance), [projects.data, f.instance]);
  // Per-project counts come from one aggregate when available. Thread counts and an older service use the per-project overview.
  const needsFallback = usage.isError || (usage.data !== undefined && usage.data.some((u) => u.observed_threads === undefined));
  const stats = useOverviews(list.slice(0, PER_PROJECT).map((p) => ({ ...base, project: p.source_id })), needsFallback);
  // The same turns the Overview reads, so each project's daily trace matches the chart there.
  const live = useLiveTurns({ instance: f.instance, status: f.status });
  // When each project last saw a turn, for the Last active column.
  const lastSeen = useMemo(() => {
    const m = new Map<string, string>();
    for (const t of live.rows) if (t.occurred_at > (m.get(t.project_id) ?? '')) m.set(t.project_id, t.occurred_at);
    return m;
  }, [live.rows]);
  const trend = useMemo(() => {
    const inWindow = live.rows.filter((t) => t.total !== null && inTimeRange(t.occurred_at, f));
    const days = stackByDay(inWindow, (t) => t.occurred_at, (t) => t.project_id, timezone, (t) => t.total!);
    const by = new Map<string, number[]>();
    for (const id of new Set(inWindow.map((t) => t.project_id))) by.set(id, days.map((d) => Number(d[id] ?? 0)));
    return by;
  }, [live.rows, f, timezone]);
  // All sparklines share one top, so a small project looks small.
  const trendMax = useMemo(() => Math.max(1, ...[...trend.values()].flat()), [trend]);
  // Projects outnumber colours. When two share one, the later id is dashed, as on the Overview chart.
  const dashedIds = useMemo(() => {
    const first = new Map<string, string>();
    const out = new Set<string>();
    for (const p of [...list].sort((a, b) => a.source_id.localeCompare(b.source_id))) {
      const c = projectColor(p.source_id);
      if (first.has(c)) out.add(p.source_id); else first.set(c, p.source_id);
    }
    return out;
  }, [list]);
  const tokenFallback = useMemo(() => tokensByKey(turns.data?.rows ?? [], (t) => t.project_id, (t) => t.total, hasTurnUsage), [turns.data]);

  const rows: Row[] = useMemo(() => {
    const byId = new Map((usage.data ?? []).map((u) => [u.identity, u]));
    const raw = list.map((p, i) => {
      const u = byId.get(p.source_id);
      const c = i < PER_PROJECT ? stats[i]?.data : undefined;
      // With the aggregate in hand, a project it does not list had no records in the window, which is a true zero.
      const usageReady = usage.data !== undefined && !needsFallback;
      const pick = (fromUsage: number | undefined, kind: string) => fromUsage ?? (usageReady ? 0 : c ? c[kind] ?? 0 : null);
      const alias = p.data?.git_remote_alias ?? p.data?.repository_root_alias;
      return {
        id: p.source_id, name: repairText(String(p.data?.name ?? p.source_id)), alias: typeof alias === 'string' ? alias : null, created: p.occurred_at,
        threads: pick(u?.observed_threads, 'thread'), prompts: pick(u?.observed_prompts, 'prompt'), runs: pick(u?.observed_runs, 'run'), turns: pick(u?.observed_provider_turns, 'model_turn'),
        tools: pick(u?.observed_tool_calls, 'tool'), agents: pick(u?.observed_agents, 'agent'),
        tokens: u ? u.total_tokens : tokenFallback.get(p.source_id)?.total ?? null, share: 0,
        atLeast: !!u && u.total_tokens !== null && u.reported_turns !== undefined && u.reported_turns < u.observed_provider_turns,
        countsFailed: !u && !usageReady && i < PER_PROJECT && !!stats[i]?.isError,
      };
    });
    const max = Math.max(1, ...raw.map((r) => r.tokens ?? 0));
    return raw.map((r) => ({ ...r, share: (r.tokens ?? 0) / max }));
  }, [list, usage.data, stats, tokenFallback, needsFallback]);

  const [showIdle, setShowIdle] = useState(false);
  // Projects with nothing in the window fold under one button, so the ones that ran stand out.
  const isIdle = (r: Row) => !r.tokens && !r.threads && !r.prompts && !r.tools && !r.agents && !r.turns && r.threads !== null;
  const active = rows.filter((r) => !isIdle(r));
  const idle = rows.length - active.length;
  const loading = usage.isPending || (needsFallback && stats.some((q) => q.isPending));
  const num = (v: number | null, failed = false) => (v !== null ? (v === 0 ? <span className="dim">0</span> : fmtInt(v)) : failed ? <NotLoaded /> : loading ? <span className="fine" role="status" aria-label="Loading">…</span> : <Unknown label="Not counted" why={`Only the first ${PER_PROJECT} projects are counted one by one when the service has no project totals.`} />);
  const hasTokens = loading || rows.some((r) => r.tokens !== null);
  const columns: Column<Row>[] = [
    {
      key: 'name', header: 'Project', sort: (r) => r.name, className: 'cell-title',
      render: (r) => (
        <>
          {/* The same colour the project has on the Overview chart, which comes from its id alone. */}
          <AppLink className="row-link" href={hrefPatch({ project: f.project === r.id ? null : r.id })} ariaCurrent={f.project === r.id ? 'true' : undefined} title={f.project === r.id ? 'Close this project' : 'Show this project'}><Folder className="project-swatch" size={14} aria-hidden="true"  />{r.name}<ChevronRight size={14} aria-hidden="true" /></AppLink>
          {r.alias && r.alias !== r.name && <span className="project-sub mono" title={r.alias}>{r.alias.split('/').slice(-2).join('/')}</span>}
        </>
      ),
    },
    ...(hasTokens ? [{
      key: 'tokens', header: 'Tokens', align: 'end' as const, sort: (r: Row) => r.tokens,
      render: (r: Row) => (
        <span className="token-cell">
          <span className="bar-cell-track" aria-hidden="true"><span style={{ inlineSize: `${r.share * 100}%`, background: projectColor(r.id) }} /></span>
          {loading && r.tokens === null ? <span className="fine" role="status" aria-label="Loading">…</span> : r.tokens === null && r.turns === 0 ? <span className="dim">No activity</span> : <>{r.atLeast && <span className="lower-bound" title="Some turns reported no total"><span aria-hidden="true">≥</span><span className="sr-only">at least </span></span>}<Tokens v={r.tokens} /></>}
        </span>
      ),
    }] : []),
    { key: 'trend', header: 'Tokens per day', render: (r) => {
      const values = trend.get(r.id);
      if (values?.some((v) => v > 0)) return <span className="trend-cell" style={{ color: projectColor(r.id) }} title={`Peak ${fmtCompact(Math.max(...values))} reported tokens in a loaded day; all rows share one scale`}><Sparkline values={values} max={trendMax} label={`${r.name}, reported tokens per day from loaded readings`} /></span>;
      if (loading) return <span className="fine" role="status" aria-label="Loading">…</span>;
      if (r.countsFailed) return <NotLoaded />;
      if (r.turns === 0) return <span className="dim">No activity</span>;
      if (r.tokens === 0 && !r.atLeast) return <span className="dim" title="The project aggregate reports zero tokens in this window">0</span>;
      if (r.tokens === null || r.atLeast && r.tokens === 0) return <Unknown label="Not reported" why="No complete token total was reported for this project in this window." />;
      const state = live.coverage(f.since ? Date.parse(f.since) : -Infinity);
      if (state === 'loading') return <span className="fine" role="status" aria-label="Loading daily readings">…</span>;
      if (state === 'failed') return <NotLoaded />;
      return <Unknown label="No daily readings" why="The project total is known, but no daily token totals are present in the loaded readings." />;
    } },
    { key: 'threads', header: 'Threads', align: 'end', sort: (r) => r.threads, render: (r) => (r.threads ? <AppLink className="link" href={hrefPage('Threads', { project: r.id })} ariaLabel={`${fmtInt(r.threads)} threads in ${r.name}`}>{fmtInt(r.threads)}</AppLink> : num(r.threads, r.countsFailed)) },
    { key: 'prompts', header: 'Prompts', align: 'end', sort: (r) => r.prompts, render: (r) => num(r.prompts, r.countsFailed) },

    { key: 'tools', header: 'Tool calls', align: 'end', sort: (r) => r.tools, render: (r) => num(r.tools, r.countsFailed) },
    { key: 'agents', header: 'Sub-agents', align: 'end', sort: (r) => r.agents, render: (r) => num(r.agents, r.countsFailed) },
    { key: 'last', header: 'Last active', sort: (r) => lastSeen.get(r.id) ?? null, render: (r) => { const at = lastSeen.get(r.id); return at ? <time dateTime={at} title={fmtDateTime(at, timezone)}>{fmtRelative(at)}</time> : <span className="sr-only">No turns recorded</span>; } },
    { key: 'created', header: 'First seen', csvOnly: true, sort: (r) => r.created, render: () => null },
    { key: 'runs', header: 'Runs', wide: true, align: 'end', sort: (r) => r.runs, render: (r) => num(r.runs, r.countsFailed) },
    { key: 'turns', header: 'Provider turns', wide: true, align: 'end', sort: (r) => r.turns, render: (r) => num(r.turns, r.countsFailed) },
  ];

  const focusId = f.project ?? (list.length === 1 ? list[0].source_id : undefined);
  const focus = list.find((p) => p.source_id === focusId);

  if (isFuture(f)) return <NotYetPage title="Projects" />;

  return (
    <>
      <PageHeader title="Projects" lead={(() => {
        const sum = rows.reduce((a, r) => a + (r.tokens ?? 0), 0);
        const top = [...rows].sort((a, b) => (b.tokens ?? 0) - (a.tokens ?? 0))[0];
        return !loading && top && sum && top.tokens ? <>{top.name} took {fmtPct(top.tokens / sum)} of the reported tokens; {fmtInt(active.length)} of {fmtInt(rows.length)} projects were active.</> : 'Where the work went.';
      })()} />
      {focus && <ProjectDetail projectId={focus.source_id} name={repairText(String(focus.data?.name ?? focus.source_id))} base={base} />}
      {f.project && projects.data && !focus && (
        // A project id from an old link or a typo matches nothing, which is said instead of looking like an ordinary full list.
        <Panel>
          <EmptyState title="No such project" compact>
            <p>No imported project has the id <code>{f.project}</code>. Every project is listed below. <AppLink className="link" href={hrefPatch({ project: null })}>Clear the project filter</AppLink></p>
          </EmptyState>
        </Panel>
      )}
      {list.length > 0 && (loading || (hasTokens && rows.some((r) => (r.tokens ?? 0) > 0))) && (
        <Panel title="Share of reported tokens" className="share-panel">
          {loading && <div className="share-slot skeleton" role="status" aria-label="Loading the share of tokens" />}
          {!loading && <ShareStrip label="Tokens by project" legend={8} note={rows.some((r) => r.atLeast) ? 'Some projects are lower bounds (≥ below)' : undefined} items={rows.map((r) => ({ key: r.id, text: r.name, label: r.name, value: r.tokens ?? 0, color: projectColor(r.id), dashed: dashedIds.has(r.id), href: hrefPatch({ project: r.id }) }))} />}
        </Panel>
      )}
      <Panel title="All projects" hint="Identified by T3 project id. Names come from the source and are redacted. Daily traces use only loaded readings with reported totals and can be incomplete. Open a project for its models, branches and threads." flush>
        <Async query={projects} skeleton={<div className="pad"><SkeletonRows label="Loading projects" /></div>} isEmpty={() => !list.length} empty={<NoRecords />}>
          {() => <DataTable rows={showIdle || !!f.project ? rows : active} columns={columns} rowKey={(r) => r.id} caption="Projects" defaultSort={hasTokens ? { key: 'tokens', dir: 'desc' } : { key: 'prompts', dir: 'desc' }} exportName="runtrace-projects" />}
        </Async>
        {idle > 0 && !f.project && (
          <button type="button" className="btn btn-quiet fold-btn" aria-expanded={showIdle} onClick={() => setShowIdle((v) => !v)}>
            {showIdle ? `Hide ${plural(idle, 'project')} with no activity` : `${plural(idle, 'more project')} with no activity in this window`}
          </button>
        )}
      </Panel>
    </>
  );
}

function ProjectDetail({ projectId, name, base }: { projectId: string; name: string; base: Filters }) {
  const { hrefPage } = useUrl();
  const { timezone } = useSettings();
  const f: Filters = { ...base, project: projectId };
  const totals = useOverview(f);
  const hourly = useHourly(f);
  const models = useModels(f);
  const threads = useThreads(f);
  const agents = useAgents(f);

  const series = useMemo(() => bucketActivity(hourly.data ?? [], timezone), [hourly.data, timezone]);
  const inWindow = useMemo(() => (threads.data?.rows ?? []).filter((t) => inTimeRange(t.occurred_at, { since: f.since, until: f.until })), [threads.data, f.since, f.until]);
  const branches = useMemo(() => {
    const m = new Map<string, number>();
    for (const t of inWindow) { const b = t.branch ?? 'No branch recorded'; m.set(b, (m.get(b) ?? 0) + 1); }
    return [...m].sort((a, b) => b[1] - a[1]);
  }, [inWindow]);
  const primaries = useMemo(() => inWindow.filter((t) => t.type !== 'child'), [inWindow]);
  const kidCount = useMemo(() => {
    const m = new Map<string, number>();
    for (const a of agents.data?.rows ?? []) m.set(a.thread_id, (m.get(a.thread_id) ?? 0) + 1);
    return m;
  }, [agents.data]);
  const c = totals.data ?? {};
  const summary = useMemo(() => tokenSummary(models.data ?? []), [models.data]);
  const hasTokens = summary.total !== null;
  const last = inWindow[0]?.occurred_at;

  return (
    <>
      <h2 className="section-title">{name}</h2>
      <StatRow label={`${name} summary`}>
        <Stat label="Threads" value={threads.isPending ? '…' : fmtInt(inWindow.length)} sub={`${fmtInt(primaries.length)} primary · ${fmtInt(inWindow.length - primaries.length)} delegated`} />
        <Stat label="Prompts" value={fmtInt(c.prompt ?? 0)} sub={`${fmtInt(c.answer ?? 0)} answers`} />
        <Stat label="Tool calls" value={fmtInt(c.tool ?? 0)} sub={c.prompt ? `${((c.tool ?? 0) / c.prompt).toFixed(1)} per prompt` : undefined} />
        <Stat label="Latest thread" value={last ? fmtRelative(last) : '—'} sub={last ? fmtShortDateTime(last, timezone) : undefined} />
      </StatRow>
      <div className="split">
        <ChartPanel
          className="grow-2"
          title="Prompt activity"
          sub={series.unit === 'hour' ? 'Prompts per hour' : 'Prompts per day'}
          chart={<Async query={hourly} skeleton={<Skeleton height="220px" label="Loading activity" />} isEmpty={(d) => !d.length} compact>{() => <ActivityChart series={series} tz={timezone} height={220} />}</Async>}
          table={<table><thead><tr><th scope="col">Time</th><th scope="col" className="num">Prompts</th></tr></thead><tbody>{series.points.map((p) => <tr key={p.key}><td>{fmtShortDateTime(p.iso, timezone)}</td><td className="num">{fmtInt(p.value)}</td></tr>)}</tbody></table>}
        />
        <Panel className="grow-1" title="Token usage" sub="This project">
          <Async query={models} skeleton={<SkeletonRows label="Loading token usage" />} compact>{() => <TokenFacts s={summary} />}</Async>
        </Panel>
      </div>
      <div className="grid-3">
        <Panel title="Primary threads" sub="Newest first" action={<AppLink className="link" href={hrefPage('Threads', { project: projectId })}>All threads</AppLink>}>
          <Async query={threads} skeleton={<SkeletonRows label="Loading threads" />} isEmpty={() => !primaries.length} compact>
            {() => (
              <ul className="list">
                {primaries.slice(0, 6).map((t) => (
                  <li key={t.id}>
                    <AppLink className="list-title" href={hrefPage('Threads', { id: t.source_id, instance: t.instance_id, project: projectId })}>{t.title}</AppLink>
                    <div className="list-meta">
                      <span>{fmtShortDateTime(t.occurred_at, timezone)}</span>
                      {t.branch && <span className="mono">{t.branch}</span>}
                      {(kidCount.get(t.source_id) ?? 0) > 0 && <Tag>{plural(kidCount.get(t.source_id)!, 'sub-agent')}</Tag>}
                    </div>
                  </li>
                ))}
              </ul>
            )}
          </Async>
        </Panel>
        <Panel title="Models" sub={hasTokens ? 'By complete-turn tokens' : 'By observed runs'}>
          <Async query={models} skeleton={<SkeletonRows label="Loading models" />} isEmpty={(d) => !d.length} compact>
            {(rows) => (
              <RankedBars
                label="Models in this project" limit={5}
                items={[...rows].sort((a, b) => (hasTokens ? (b.total_tokens ?? -1) - (a.total_tokens ?? -1) : b.observed_runs - a.observed_runs)).map((m) => ({
                  key: m.model ?? 'not-recorded', label: m.model ? <ModelName model={m.model} /> : <span className="mono">Model not recorded</span>,
                  value: hasTokens ? m.total_tokens ?? 0 : m.observed_runs,
                  display: hasTokens ? <Tokens v={m.total_tokens} /> : fmtCompact(m.observed_runs),
                }))}
              />
            )}
          </Async>
        </Panel>
        <Panel title="Branches" sub="Threads by recorded branch">
          <Async query={threads} skeleton={<SkeletonRows label="Loading branches" />} isEmpty={() => !branches.length} compact>
            {() => <RankedBars label="Threads by branch" limit={6} items={branches.map(([b, n]) => ({ key: b, label: <span className="mono">{b}</span>, value: n }))} />}
          </Async>
        </Panel>
      </div>
    </>
  );
}
