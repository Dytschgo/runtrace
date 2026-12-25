import { useMemo, useState } from 'react';
import { ArrowLeft, ArrowLeftRight } from 'lucide-react';
import { ModelName } from '../components/model';
import { AppLink, Async, EmptyState, Hint, PageHeader, Panel, SkeletonRows, Unknown } from '../components/ui';
import { compareRows, signed, type CompareCell, type Comparison, type Run } from '../lib/compare';
import { useCompareRuns, useThreads } from '../lib/data';
import type { ThreadRow } from '../lib/entities';
import { fmtInt, fmtShortDateTime, repairText } from '../lib/format';
import { harnessName } from '../lib/harness';
import { useSettings } from '../lib/settings';
import { useUrl } from '../lib/url';

const CHOICES = 15;

export default function CompareRuns({ id }: { id: string }) {
  const { params, hrefPage, hrefPatch } = useUrl();
  const instance = params.get('instance');
  const chosen = params.get('compare');
  const second = chosen && chosen !== 'pick' ? { id: chosen, instance: params.get('compare_instance') } : null;
  const comparison = useCompareRuns({ id, instance }, second);
  return (
    <>
      <AppLink className="back" href={hrefPatch({ compare: null, compare_instance: null })}><ArrowLeft size={14} aria-hidden="true" /> Thread</AppLink>
      <PageHeader
        title="Compare two runs"
        lead={second ? 'Change is the second run minus the first.' : 'Choose the run to compare with. A run is one whole thread.'}
        action={second && (
          <>
            <AppLink className="btn" href={hrefPage('Threads', { id: second.id, instance: second.instance, compare: id, compare_instance: instance })}><ArrowLeftRight size={14} aria-hidden="true" /> Swap</AppLink>
            <AppLink className="btn" href={hrefPatch({ compare: 'pick', compare_instance: null })}>Choose another run</AppLink>
          </>
        )}
      />
      {second
        ? <Async query={comparison} skeleton={<SkeletonRows rows={10} label="Loading the comparison" />}>{(c) => <Result comparison={c} />}</Async>
        : <Picker id={id} instance={instance} />}
    </>
  );
}

/** Recent runs, those of the same project first, because two attempts at one task usually share it. */
function Picker({ id, instance }: { id: string; instance: string | null }) {
  const { hrefPatch } = useUrl();
  const { timezone } = useSettings();
  const threads = useThreads({});
  const [text, setText] = useState('');
  const { first, found } = useMemo(() => {
    const rows = threads.data?.rows ?? [];
    const first = rows.find((t) => t.source_id === id && (!instance || t.instance_id === instance));
    const needle = text.trim().toLowerCase();
    const near = (t: ThreadRow) => (t.project_id === first?.project_id && t.instance_id === first?.instance_id ? 1 : 0);
    const found = rows.filter((t) => t !== first && (!needle || t.title.toLowerCase().includes(needle)))
      .sort((a, b) => near(b) - near(a) || Date.parse(b.occurred_at) - Date.parse(a.occurred_at));
    return { first, found };
  }, [threads.data, id, instance, text]);
  return (
    <Panel
      title={first ? `Compare “${first.title}” with` : 'Compare with'}
      action={<label className="field field-search"><span className="sr-only">Filter runs by title</span><input type="search" placeholder="Filter by title" value={text} onChange={(e) => setText(e.target.value)} /></label>}
      flush
    >
      <Async query={threads} skeleton={<div className="pad"><SkeletonRows rows={8} label="Loading runs" /></div>}>
        {() => (found.length ? (
          <div className="table-scroll" tabIndex={0} role="region" aria-label="Runs to compare with">
            <table>
              <thead><tr><th scope="col">Run</th><th scope="col">Model</th><th scope="col">Started</th></tr></thead>
              <tbody>
                {found.slice(0, CHOICES).map((t) => (
                  <tr key={t.id}>
                    <td className="cell-title"><AppLink className="link" href={hrefPatch({ compare: t.source_id, compare_instance: t.instance_id })}>{t.title}</AppLink></td>
                    <td>{t.model ? <ModelName model={t.model} /> : <Unknown label="Unknown" />}</td>
                    <td><time dateTime={t.occurred_at}>{fmtShortDateTime(t.occurred_at, timezone)}</time></td>
                  </tr>
                ))}
              </tbody>
            </table>
            {found.length > CHOICES && <p className="fine pad">Showing {CHOICES} of {fmtInt(found.length)}. Filter by title to find others.</p>}
          </div>
        ) : <EmptyState compact title="No other run found"><p>Try a shorter title.</p></EmptyState>)}
      </Async>
    </Panel>
  );
}

function RunHead({ run, name }: { run: Run; name: string }) {
  const { hrefPage } = useUrl();
  const { timezone } = useSettings();
  return (
    <th scope="col" className="num compare-run">
      <span className="fine">{name}</span>
      <AppLink className="link" href={hrefPage('Threads', { id: run.id, instance: run.instance_id })}>{repairText(run.title ?? '') || 'Untitled thread'}</AppLink>
      <span className="fine">{[run.harness && harnessName(run.harness), run.models.join(', ')].filter(Boolean).join(' · ') || 'Model not recorded'}</span>
      <time className="fine" dateTime={run.started_at}>{fmtShortDateTime(run.started_at, timezone)}</time>
    </th>
  );
}

function Value({ cell }: { cell: CompareCell }) {
  if (cell.text === null) return <Unknown label="Not recorded" />;
  return <>{cell.atLeast && <span className="fine">at least </span>}{cell.text}</>;
}

function Result({ comparison }: { comparison: Comparison }) {
  const rows = useMemo(() => compareRows(comparison), [comparison]);
  const [first, second] = comparison.data;
  return (
    <>
      <Panel title="What changed" hint="A difference does not show what caused it. Runs of the same task also vary on their own, so compare several before drawing a conclusion." flush>
        <div className="table-scroll" tabIndex={0} role="region" aria-label="What changed">
          <table className="compare-table">
            <thead><tr><th scope="col">Measure</th><RunHead run={first} name="First run" /><RunHead run={second} name="Second run" /><th scope="col" className="num">Change</th></tr></thead>
            <tbody>
              {rows.map((r) => (
                <tr key={r.key}>
                  <th scope="row">{r.label}{r.why && <> <Hint label={`About ${r.label}`}>{r.why}</Hint></>}</th>
                  <td className="num"><Value cell={r.cells[0]} /></td>
                  <td className="num"><Value cell={r.cells[1]} /></td>
                  <td className="num">{r.change === null ? <Unknown label="Unknown" why="At least one run is not fully recorded." /> : <b>{r.change}</b>}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      </Panel>
      <Panel title="Tool calls by name" sub="Largest difference first" flush>
        {comparison.tools.length ? (
          <div className="table-scroll" tabIndex={0} role="region" aria-label="Tool calls by name">
            <table>
              <thead><tr><th scope="col">Tool</th><th scope="col" className="num">First run</th><th scope="col" className="num">Second run</th><th scope="col" className="num">Change</th></tr></thead>
              <tbody>
                {comparison.tools.map((t) => (
                  <tr key={t.name}><th scope="row" className="mono">{t.name}</th><td className="num">{fmtInt(t.first)}</td><td className="num">{fmtInt(t.second)}</td><td className="num">{signed(t.change, fmtInt)}</td></tr>
                ))}
              </tbody>
            </table>
          </div>
        ) : <EmptyState compact title="Neither run has recorded tool calls" />}
      </Panel>
    </>
  );
}
