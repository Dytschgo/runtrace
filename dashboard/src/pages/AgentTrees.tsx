import { useEffect, useMemo, useRef, useState, type KeyboardEvent } from 'react';
import { ModelName } from '../components/model';
import { useQuery } from '@tanstack/react-query';
import { ChevronDown, ChevronRight, ExternalLink, Network, TriangleAlert , XCircle } from 'lucide-react';
import { DataTable, type Column } from '../components/DataTable';
import { AppLink, EmptyState, ErrorState, NotLoaded, PageHeader, Panel, SkeletonRows, Stat, StatRow, StatusBadge, Tag, Tokens, Unknown } from '../components/ui';
import { windowTokens, type ThreadTokens } from '../lib/analytics';
import { getEntities } from '../lib/api';
import { useAgents, useFilters, useLiveTurns, useThreads, useThreadTokens } from '../lib/data';
import { apiParams } from '../lib/filters';
import { sourceKey, toAgent } from '../lib/entities';
import type { Entity } from '../lib/types';
import { fmtClock, fmtDateTime, fmtDay, fmtDuration, fmtInt } from '../lib/format';
import { useSettings } from '../lib/settings';
import { buildForest, observedCriticalPath, recordedSpans, compressAxis, flatten, forestInView, treeStats, type EdgeEvidence, type TreeNode } from '../lib/tree';
import { useUrl } from '../lib/url';

const tokenKey = (n: TreeNode) => n.thread ? sourceKey(n.thread.instance_id, n.thread.source_id) : '';

const EVIDENCE: Record<EdgeEvidence, string> = {
  both: 'Agent record and thread lineage agree',
  agent_record: 'Agent record (child_thread_id)',
  thread_lineage: 'Thread lineage (relationship: subagent)',
};

export default function AgentTrees() {
  const { params, hrefPatch } = useUrl();
  const { timezone } = useSettings();
  const f = useFilters();
  // Lineage is read whole per project: a time or model filter must never cut a parent out and orphan its children.
  const threads = useThreads({ project: f.project, instance: f.instance, status: f.status });
  const agents = useAgents({ project: f.project, instance: f.instance, status: f.status });
  const lifetime = useThreadTokens({ project: f.project, instance: f.instance, status: f.status });
  // With a window, tokens are the ones used inside it, from the same turns the Overview reads. The tree itself is still drawn whole.
  const windowed = !!(f.since || f.until);
  const liveTurns = useLiveTurns(f, windowed);
  const windowStart = f.since ? Date.parse(f.since) : -Infinity;
  // Whether the turns cover this window comes from one place, so this page, Threads and the Overview agree.
  const coverage = windowed ? liveTurns.coverage(windowStart) : 'ready';
  const turnsReady = coverage === 'ready';
  const win = useMemo(() => (windowed ? windowTokens(liveTurns.rows, f) : null), [windowed, liveTurns.rows, f]);
  const tokens = win ? win.byThread : lifetime;
  const treeTokens = (root: TreeNode) => flatten(root).reduce<number | null>((s, n) => { const v = tokens.get(tokenKey(n))?.total; return v == null ? s : (s ?? 0) + v; }, null);
  const treeShort = (root: TreeNode) => flatten(root).some((n) => { const u = tokens.get(tokenKey(n)); return !!u && (u.withTotal ?? u.withUsage) < u.turns; });

  const forest = useMemo(() => (threads.data && agents.data ? buildForest(threads.data.rows, agents.data.rows) : null), [threads.data, agents.data]);
  const view = useMemo(() => (forest ? forestInView(forest.roots, f) : null), [forest, f]);
  // With a window, a tree is listed only when it delegated inside it, so the list, the counts and the Overview agree.
  const scored = useMemo(() => (view?.trees ?? []).map((root) => ({ root, stats: treeStats(root, f) })), [view, f]);
  const trees = useMemo(() => (f.since || f.until ? scored.filter((t) => t.stats.delegated > 0) : scored), [scored, f.since, f.until]);
  const quietTrees = scored.length - trees.length;

  const selectedKey = params.get('root');
  const selected = trees.find((t) => t.root.key === selectedKey || t.root.thread?.source_id === selectedKey) ?? trees[0];
  const scanIncomplete = threads.data?.complete === false || agents.data?.complete === false;

  type Row = (typeof trees)[number];
  const maxBusy = Math.max(1, ...trees.map((t) => t.stats.busyMs ?? 0));
  const columns: Column<Row>[] = [
    {
      key: 'title', header: 'Root thread', sort: (t) => t.root.title, className: 'cell-title',
      render: (t) => <AppLink className="row-link" href={hrefPatch({ root: t.root.key, node: null })} ariaCurrent={t === selected ? 'true' : undefined}><span>{t.root.title}</span></AppLink>,
    },
    { key: 'agents', header: 'Sub-agents', align: 'end', sort: (t) => t.stats.delegated, render: (t) => <span className="agent-dots"><span aria-hidden="true">{Array.from({ length: Math.min(8, t.stats.delegated) }, (_, i) => <i key={i} />)}</span>{t.stats.wholeTree !== t.stats.delegated ? <span title={`${fmtInt(t.stats.delegated)} started in this window, of ${fmtInt(t.stats.wholeTree)} in the whole tree`}>{fmtInt(t.stats.delegated)} <small className="fine">of {fmtInt(t.stats.wholeTree)}</small></span> : fmtInt(t.stats.delegated)}</span> },
    { key: 'depth', header: 'Depth', align: 'end', className: 'hide-narrow', sort: (t) => t.stats.maxDepth, render: (t) => fmtInt(t.stats.maxDepth) },
    { key: 'fanout', header: 'Fan-out', align: 'end', className: 'hide-narrow', sort: (t) => t.stats.maxFanout, render: (t) => fmtInt(t.stats.maxFanout) },
    { key: 'parallel', header: 'Peak parallel', align: 'end', className: 'hide-narrow', sort: (t) => t.stats.peakParallel, render: (t) => fmtInt(t.stats.peakParallel) },
    { key: 'busy', header: 'Busy time', align: 'end', sort: (t) => t.stats.busyMs, render: (t) => <span className="token-cell"><span className="bar-cell-track" aria-hidden="true"><span style={{ inlineSize: `${((t.stats.busyMs ?? 0) / maxBusy) * 100}%` }} /></span>{fmtDuration(t.stats.busyMs)}</span> },
    { key: 'tokens', header: 'Tree tokens', align: 'end', sort: (t) => treeTokens(t.root), render: (t) => { if (coverage === 'failed') return <NotLoaded />; if (!turnsReady) return <span className="fine" aria-label="Loading">…</span>; const v = treeTokens(t.root); const ran = flatten(t.root).some((n) => (tokens.get(tokenKey(n))?.turns ?? 0) > 0); return v === null && windowed && !ran ? <span className="fine">None here</span> : v === null || (v === 0 && treeShort(t.root)) ? <Unknown label="No complete total" why="Turns ran here but none with a total, or those with one summed to 0 while others reported none." /> : <>{v !== null && treeShort(t.root) && <span className="lower-bound" title="Some turns reported no total"><span aria-hidden="true">≥</span><span className="sr-only">at least </span></span>}<Tokens v={v} /></>; } },
    { key: 'start', header: 'Started', sort: (t) => t.root.start, render: (t) => (t.root.start ? <time dateTime={new Date(t.root.start).toISOString()}>{fmtDay(new Date(t.root.start).toISOString(), timezone)}</time> : <span className="fine">Unknown</span>) },
  ];

  const error = threads.error ?? agents.error;
  const totals = useMemo(() => ({
    agents: trees.reduce((s, t) => s + t.stats.delegated, 0),
    returned: trees.reduce((s, t) => s + t.stats.returned, 0),
    notReturned: trees.reduce((s, t) => s + t.stats.notReturned, 0),
    unknown: trees.reduce((s, t) => s + t.stats.returnUnknown, 0),
    failed: trees.reduce((s, t) => s + flatten(t.root).filter((n) => n.depth > 0 && n.agent?.status === 'failed').length, 0),
    deepest: Math.max(0, ...trees.map((t) => t.stats.maxDepth)),
  }), [trees]);

  return (
    <>
      <PageHeader title="Agent Trees" lead={trees.length ? <>{fmtInt(trees.length)} {trees.length === 1 ? 'thread' : 'threads'} handed work to {fmtInt(totals.agents)} sub-agents, up to {fmtInt(totals.deepest)} {totals.deepest === 1 ? 'level' : 'levels'} deep.</> : 'Recorded parent links only.'} />
      {error ? <Panel><ErrorState error={error} onRetry={() => { threads.refetch(); agents.refetch(); }} /></Panel>
        : !forest ? <Panel><SkeletonRows rows={8} label="Loading agent trees" /></Panel>
          : !trees.length ? (
            <Panel>
              {f.since && Date.parse(f.since) > Date.now() ? (
                <EmptyState icon={<Network size={20} />} title="Not yet">
                  <p>This window starts later than now, so nothing is known about it yet.</p>
                </EmptyState>
              ) : (
              <EmptyState icon={<Network size={20} />} title="No delegation recorded in this view">
                <p>{(view?.standalone ?? 0) + quietTrees ? `${fmtInt((view?.standalone ?? 0) + quietTrees)} ${(view?.standalone ?? 0) + quietTrees === 1 ? 'thread' : 'threads'} in this view started no sub-agent here.` : 'No threads ran in this view.'} Widen the filters to see other trees.</p>
              </EmptyState>
              )}
            </Panel>
          ) : (
            <>
              <StatRow label="Delegation summary">
                <Stat label="Delegating threads" value={fmtInt(trees.length)} sub={`${fmtInt((view?.standalone ?? 0) + quietTrees)} others did not delegate`} />
                <Stat label="Sub-agents" value={fmtInt(totals.agents)} sub={totals.failed ? <span className="status status-crit"><XCircle size={12} aria-hidden="true" />{fmtInt(totals.failed)} failed</span> : f.since || f.until ? 'Started in this window' : 'Each one a recorded parent link'} />
                <Stat label="Deepest level" value={fmtInt(totals.deepest)} />
                <Stat
                  label="Results delivered" value={`${fmtInt(totals.returned)} of ${fmtInt(totals.returned + totals.notReturned + totals.unknown)}`}
                  sub={totals.unknown || totals.notReturned || totals.failed ? <>{totals.notReturned ? `${fmtInt(totals.notReturned)} not delivered · ` : ''}{totals.unknown ? <>{fmtInt(totals.unknown)} <span className="unknown unknown-inline">not recorded</span></> : null}</> : 'All recorded'}
                />
              </StatRow>

              {(forest.missingParents > 0 || forest.cycles > 0 || forest.conflicts > 0 || scanIncomplete) && (
                <div className="banner banner-soft" role="status">
                  <TriangleAlert size={15} aria-hidden="true" />
                  <span>
                    {forest.missingParents > 0 && `${fmtInt(forest.missingParents)} recorded parents are not imported, so those threads appear as roots. `}
                    {forest.cycles > 0 && `${fmtInt(forest.cycles)} links would form a loop and were not drawn. `}
                    {forest.conflicts > 0 && `${fmtInt(forest.conflicts)} threads have conflicting parent records; the agent record was used. `}
                    {scanIncomplete && 'Only the newest threads and agents were read, so older links may be missing.'}
                  </span>
                </div>
              )}

              <div className="wide-row">
              <Panel title="Delegating threads" sub="Pick one to inspect" flush id="trees-list">
                <DataTable rows={trees} columns={columns} rowKey={(t) => t.root.key} caption="Threads that delegated" prefix="tr" defaultSort={{ key: 'start', dir: 'desc' }} />
              </Panel>

              {selected && <TreeView key={selected.root.key} root={selected.root} tz={timezone} tokens={tokens} win={windowed ? f : undefined} />}
              </div>
            </>
          )}
    </>
  );
}

function TreeView({ root, tz, tokens, win }: { root: TreeNode; tz: string; tokens: Map<string, ThreadTokens>; win?: { since?: string; until?: string } }) {
  const { params, set, hrefPage } = useUrl();
  const [collapsed, setCollapsed] = useState<Set<string>>(new Set());
  const rows = useMemo(() => flatten(root, collapsed), [root, collapsed]);
  const all = useMemo(() => flatten(root), [root]);
  const stats = useMemo(() => treeStats(root, win), [root, win]);
  const critical = useMemo(() => observedCriticalPath(root), [root]);
  const axis = useMemo(() => compressAxis(all.filter((n) => n.depth > 0).flatMap((n) => recordedSpans(n).flatMap((s) => s.start !== null && s.end !== null && s.end >= s.start ? [[s.start, s.end] as [number,number]] : []))), [all]);
  const { status } = useFilters();
  const nodeKey = params.get('node');
  const selected = all.find((n) => n.key === nodeKey || n.thread?.source_id === nodeKey) ?? root;
  const [cursor, setCursor] = useState(selected.key);
  const treeRef = useRef<HTMLDivElement>(null);
  const focusCursor = useRef(false);

  useEffect(() => {
    if (focusCursor.current) {
      focusCursor.current = false;
      treeRef.current?.querySelector<HTMLElement>('[tabindex="0"][role="treeitem"]')?.focus();
    }
  }, [cursor, rows]);

  const toggle = (key: string) => setCollapsed((c) => { const n = new Set(c); if (n.has(key)) n.delete(key); else n.add(key); return n; });
  const choose = (n: TreeNode) => { setCursor(n.key); set({ node: n.key === root.key ? null : n.key }, { replace: true }); };
  // Focus follows the cursor only when a key really moved it, so a move at the edge leaves no request behind.
  const move = (key: string) => { if (key === cursor) return; focusCursor.current = true; setCursor(key); };

  const onKey = (e: KeyboardEvent, n: TreeNode, i: number) => {
    const isOpen = n.children.length > 0 && !collapsed.has(n.key);
    const handlers: Record<string, () => void> = {
      ArrowDown: () => { if (rows[i + 1]) move(rows[i + 1].key); },
      ArrowUp: () => { if (rows[i - 1]) move(rows[i - 1].key); },
      Home: () => move(rows[0].key),
      End: () => move(rows[rows.length - 1].key),
      ArrowRight: () => { if (n.children.length && !isOpen) toggle(n.key); else if (isOpen) move(n.children[0].key); },
      ArrowLeft: () => {
        if (isOpen) { toggle(n.key); return; }
        for (let j = i - 1; j >= 0; j--) if (rows[j].depth < n.depth) { move(rows[j].key); return; }
      },
      Enter: () => choose(n),
      ' ': () => choose(n),
    };
    const h = handlers[e.key];
    if (h) { e.preventDefault(); h(); }
  };

  const hasTimes = axis.end > axis.start;
  const rootTokens = tokens.get(tokenKey(root))?.total ?? null;
  const childTokens = all.filter((n) => n.depth > 0).reduce<number | null>((s, n) => { const v = tokens.get(tokenKey(n))?.total; return v == null ? s : (s ?? 0) + v; }, null);
  // A sum is a lower bound when any turn behind it reported no total.
  const short = (n: TreeNode) => { const u = tokens.get(tokenKey(n)); return !!u && (u.withTotal ?? u.withUsage) < u.turns; };
  const childShort = all.some((n) => n.depth > 0 && short(n));
  const fullAgent = useQuery({
    queryKey: ['agent-full', selected.agent?.source_id, selected.agent?.instance_id, status],
    enabled: !!selected.agent,
    queryFn: async ({ signal }) => {
      const rows = await getEntities<Entity>('agents', apiParams('agents', { instance: selected.agent!.instance_id, status }, { id: selected.agent!.source_id, limit: 1, include_content: 'true' }), signal);
      const row = rows.find((r) => r.source_id === selected.agent!.source_id);
      return row ? toAgent(row) : null;
    },
  });
  const agentText = fullAgent.data ?? selected.agent;

  return (
    <div className="split split-tree" ref={(el) => {
      // A phone lists the trees above the chosen one, so picking a row scrolls to its tree.
      if (el && typeof matchMedia === 'function' && matchMedia('(max-width: 760px)').matches && document.activeElement?.closest('.data-table')) el.scrollIntoView({ block: 'start', behavior: 'smooth' });
    }}>
      <Panel
        className="grow-3"
        title={root.title}
        sub={hasTimes ? <>{fmtDateTime(new Date(axis.start).toISOString(), tz)} – {fmtDateTime(new Date(axis.end).toISOString(), tz)}</> : 'No completion times recorded, so no timeline can be drawn.'}
        hint={<>Each bar is one sub-agent's run on a shared time line.{axis.gaps.length ? ` Idle stretches are shortened so short runs stay visible; ${fmtInt(axis.gaps.length)} ${axis.gaps.length === 1 ? 'break is' : 'breaks are'} marked ≈ above the bars.` : ''} Repeated delegations have separate bars. The outlined bar is the span of the root's sub-agents; the root's own run time is not recorded here. Hatched is a run with no recorded end.</>}
        action={<button type="button" className="link-btn choose-tree" onClick={() => document.getElementById('trees-list')?.scrollIntoView({ behavior: 'smooth', block: 'start' })}>Choose another tree ↑</button>}
        flush
      >
        <div className="tree-stats">
          <span><b>{fmtInt(stats.delegated)}</b> sub-agents{win && stats.wholeTree !== stats.delegated ? <> <small className="fine">of {fmtInt(stats.wholeTree)} in the tree</small></> : null}</span>
          <span><b>{fmtInt(stats.maxFanout)}</b> max fan-out</span>
          <span><b>{fmtInt(stats.peakParallel)}</b> peak parallel</span>
          <span><b>{fmtDuration(stats.busyMs)}</b> busy{win ? ' in this window' : ''}</span>
          {rootTokens !== null && <span><b><AtLeast on={short(root) && rootTokens > 0} /><Tokens v={rootTokens} /></b> root tokens{win ? ' here' : ''}</span>}
          {childTokens !== null && <span><b><AtLeast on={childShort && childTokens > 0} /><Tokens v={childTokens} /></b> sub-agent tokens{win ? ' here' : ''}</span>}
          {stats.openEnded > 0 && <span><b>{fmtInt(stats.openEnded)}</b> <span className="unknown unknown-inline">no end time</span></span>}
        </div>
        <p className="fine pad" role="status" aria-label="Observed critical path coverage">
          <b>Observed critical path</b>{critical.elapsedMs === null ? ': unavailable — no complete run times.' : <>: {!critical.complete && 'at least '}{fmtDuration(critical.elapsedMs)} · {critical.tiedChains > 1 ? `${critical.tiedChains} tied chains` : 'longest timed chain'}.</>}
          {' '}{critical.timedAgents} of {critical.agents} agents fully timed{!critical.complete && ' · partial timing'}.
          {' '}Nested elapsed time is counted once along recorded links; parent waits and dependencies between siblings are not recorded. The path covers the whole tree.
        </p>
        <div className="tree-axis" aria-hidden="true">
          <span />
          <span className="tree-axis-track">{axis.gaps.map((g) => <i key={g} style={{ insetInlineStart: `${g}%` }} />)}</span>
          <span />
        </div>
        <div ref={treeRef} role="tree" aria-label={`Delegation tree for ${root.title}`} className="tree">
          {rows.map((n, i) => {
            const isParent = n.children.length > 0;
            const open = isParent && !collapsed.has(n.key);
            const spans = recordedSpans(n);
            const onPath = critical.keys.has(n.key);
            return (
              <div
                key={n.key}
                role="treeitem"
                aria-level={n.depth + 1}
                aria-expanded={isParent ? open : undefined}
                aria-selected={selected.key === n.key}
                tabIndex={cursor === n.key ? 0 : -1}
                className={`tree-row${selected.key === n.key ? ' is-selected' : ''}${onPath ? ' is-critical-path' : ''}`}
                data-critical-path={onPath || undefined}
                style={{ '--depth': n.depth } as React.CSSProperties}
                onClick={() => choose(n)}
                onFocus={() => setCursor(n.key)}
                onKeyDown={(e) => onKey(e, n, i)}
              >
                <span className="tree-label">
                  {isParent ? (
                    <button type="button" className="tree-caret" tabIndex={-1} aria-hidden="true" onClick={(e) => { e.stopPropagation(); toggle(n.key); }}>
                      {open ? <ChevronDown size={14} /> : <ChevronRight size={14} />}
                    </button>
                  ) : <span className="tree-leaf" aria-hidden="true" />}
                  {(n.thread?.model ?? n.agent?.model) && <ModelName model={(n.thread?.model ?? n.agent?.model)!} showName={false} />}
                  <span className="tree-title">{n.title}</span>
                  {onPath && <span className="tree-path-mark" title="On an observed critical path"><span aria-hidden="true">◆</span><span className="sr-only">, observed critical path</span></span>}
                  {n.agent?.status === 'failed' && <span className="tree-failed" title="This sub-agent failed"><XCircle size={12} aria-hidden="true" /><span className="sr-only">, failed</span></span>}
                </span>
                <span className="tree-track" aria-hidden="true">
                  {n.depth === 0 && hasTimes && <span className="tree-bar tree-bar-envelope" style={{ insetInlineStart: 0, inlineSize: '100%' }} />}
                  {n.depth > 0 && hasTimes && spans.map((span, index) => {
                    if (span.start === null) return null;
                    const left = axis.at(span.start);
                    const right = span.end !== null && span.end >= span.start ? axis.at(span.end) : null;
                    return right !== null
                      ? <span key={index} className={n.agent?.status === 'failed' ? 'tree-bar tree-bar-failed' : 'tree-bar'} style={{ insetInlineStart: `${left}%`, inlineSize: `${Math.max(0.5, right-left)}%` }} />
                      : <span key={index} className="tree-bar tree-bar-open" style={{ insetInlineStart: `${left}%`, inlineSize: '3%' }} />;
                  })}
                </span>
                <span className="tree-time">
                  {n.depth === 0 ? <span className="fine">{isParent ? `${fmtInt(n.children.length)} direct` : ''}</span>
                    : n.agent?.duration != null ? fmtDuration(n.agent.duration)
                      : <Unknown label="No end" why="No completion time recorded for this sub-agent." />}
                </span>
              </div>
            );
          })}
        </div>
        <p className="fine pad tree-legend">
          <span className="tree-legend-item"><span className="tree-path-mark" aria-hidden="true">◆</span>Observed critical path</span>
          <span className="tree-legend-item"><span className="tree-key" />Recorded run</span>
          <span className="tree-legend-item"><span className="tree-key tree-key-open" />No recorded end</span>
          <span className="tree-legend-item"><span className="tree-key tree-key-envelope" />Root span</span>
        </p>
      </Panel>

      <Panel className="grow-1 tree-detail" title={selected.depth === 0 ? 'Root thread' : 'Sub-agent'} sub={selected.title}>
        <dl className="facts">
          <div><dt>Model</dt><dd>{selected.agent?.model ?? selected.thread?.model ? <ModelName model={String(selected.agent?.model ?? selected.thread?.model)} /> : <Unknown label="Unknown" />}</dd></div>
          {!(selected.depth === 0 && !selected.agent) && <div><dt>Status</dt><dd><StatusBadge status={selected.agent?.status} /></dd></div>}
          <div><dt>Started</dt><dd>{selected.start ? `${fmtDay(new Date(selected.start).toISOString(), tz)} ${fmtClock(new Date(selected.start).toISOString(), tz)}` : <Unknown label="Unknown" />}</dd></div>
          {selected.depth > 0 && <div><dt>Time</dt><dd>{selected.agent?.duration != null ? fmtDuration(selected.agent.duration) : <Unknown label="Unknown" why="No completion time recorded." />}</dd></div>}
          {selected.depth > 0 && <div><dt>Result delivered</dt><dd>{selected.agent?.returned == null ? <Unknown label="Not recorded" why="No explicit delivery record. This does not mean the result was lost." /> : selected.agent.returned ? <Tag>Acknowledged</Tag> : <Tag tone="warn">Not acknowledged</Tag>}</dd></div>}
          <div><dt>{win ? 'Tokens here' : 'Tokens'}</dt><dd><AtLeast on={short(selected) && !!tokens.get(tokenKey(selected))?.total} /><Tokens v={tokens.get(tokenKey(selected))?.total} why="No provider turn with a reported total is recorded for this thread here." /></dd></div>
          {selected.evidence && <div><dt>Edge evidence</dt><dd>{EVIDENCE[selected.evidence]}</dd></div>}
          {selected.missingParent && <div><dt>Parent</dt><dd><Tag tone="warn">Recorded, not imported</Tag></dd></div>}
          {selected.depth === 0 && <div><dt>{win ? 'Direct sub-agents, whole tree' : 'Direct sub-agents'}</dt><dd>{fmtInt(selected.children.length)}</dd></div>}
        </dl>
        {agentText?.task && <TextBlock label="Task" text={agentText.task} />}
        {agentText?.result && <TextBlock label="Result" text={agentText.result} />}
        {selected.thread && <AppLink className="btn" href={hrefPage('Threads', { id: selected.thread.source_id, instance: selected.thread.instance_id })}><ExternalLink size={14} aria-hidden="true" /> Open thread</AppLink>}
      </Panel>
    </div>
  );
}

function TextBlock({ label, text }: { label: string; text: string }) {
  return (
    <details className="agent-part" open={label === 'Result'}>
      <summary>{label}</summary>
      <div className="message-text message-small">{text}</div>
    </details>
  );
}

/** The lower-bound mark for a sum that leaves out turns with no total. */
function AtLeast({ on }: { on: boolean }) {
  return on ? <span className="lower-bound" title="Some turns reported no total"><span aria-hidden="true">≥</span><span className="sr-only">at least </span></span> : null;
}
