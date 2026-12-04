import { useEffect, useMemo, useRef, useState, type PointerEvent } from 'react';
import type { Bucket, DayStack } from '../lib/analytics';
import { fmtCompact, fmtDay, fmtInt } from '../lib/format';
import { Legend, type StackSeries } from './legend';

/**
 * Daily bars drawn as plain SVG, like the Overview's trace. A chart library took a quarter of a second of main-thread
 * work to draw one of these on a phone and a third of the dashboard's script to download; these draw in a few
 * milliseconds. Hover reads a day; every chart panel can also switch to a table of the same numbers.
 */
const AXIS = 20;
const TOP = 8;
const MAX_BAR = 28;

/** A round step for about four gridlines. */
function niceStep(max: number, lines = 4) {
  if (!(max > 0)) return 1;
  const raw = max / lines;
  const mag = 10 ** Math.floor(Math.log10(raw));
  const n = raw / mag;
  return (n <= 1 ? 1 : n <= 2 ? 2 : n <= 2.5 ? 2.5 : n <= 5 ? 5 : 10) * mag;
}

interface Column { label: string; values: number[] }
interface CoreProps { columns: Column[]; names: string[]; colors: string[]; hatched?: boolean[]; height: number; format: (n: number) => string; filled?: boolean; unit?: string; yWidth: number }

function useWidth() {
  const ref = useRef<HTMLDivElement>(null);
  const [width, setWidth] = useState(0);
  useEffect(() => {
    const el = ref.current;
    if (!el) return;
    if (typeof ResizeObserver !== 'function') { setWidth(600); return; }
    const ro = new ResizeObserver(([e]) => setWidth(Math.round(e.contentRect.width)));
    ro.observe(el);
    return () => ro.disconnect();
  }, []);
  return [ref, width] as const;
}

function BarCore({ columns, names, colors, hatched = [], height, format, filled, unit, yWidth }: CoreProps) {
  const [ref, width] = useWidth();
  const [hover, setHover] = useState<number | null>(null);
  const totals = useMemo(() => columns.map((c) => c.values.reduce((a, v) => a + (v > 0 ? v : 0), 0)), [columns]);
  const step = niceStep(Math.max(0, ...totals));
  const top = Math.max(step, Math.ceil(Math.max(0, ...totals) / step) * step);
  const ticks = Array.from({ length: Math.round(top / step) + 1 }, (_, i) => i * step);
  const plotH = height - AXIS - TOP;
  const plotW = Math.max(0, width - yWidth);
  const n = columns.length;
  const band = n ? plotW / n : 0;
  const barW = Math.max(1, Math.min(MAX_BAR, band * 0.72));
  const y = (v: number) => TOP + plotH - (v / top) * plotH;
  // About one label per 72px, evenly through the days, so dates never overlap.
  const every = Math.max(1, Math.ceil(n / Math.max(1, Math.floor(plotW / 72))));
  const onMove = (e: PointerEvent<SVGSVGElement>) => {
    const box = e.currentTarget.getBoundingClientRect();
    const i = Math.floor(((e.clientX - box.left) / Math.max(1, box.width)) * n);
    setHover(i >= 0 && i < n ? i : null);
  };
  const tip = hover !== null ? columns[hover] : null;
  return (
    <div className="chart bars" ref={ref} style={{ blockSize: height }}>
      {width > 0 && (
        <>
          <div className="bars-y" style={{ inlineSize: yWidth }} aria-hidden="true">
            {ticks.map((t) => <span key={t} style={{ insetBlockStart: y(t) }}>{format(t)}</span>)}
          </div>
          <svg className="bars-plot" width={plotW} height={height} style={{ insetInlineStart: yWidth }} aria-hidden="true" onPointerMove={onMove} onPointerLeave={() => setHover(null)}>
            <defs><pattern id="bars-hatch" width="5" height="5" patternUnits="userSpaceOnUse" patternTransform="rotate(135)"><rect width="5" height="5" fill="oklch(0.2 0 none)" /><rect width="1.2" height="5" fill="oklch(0.6 0 none)" /></pattern></defs>
            {ticks.map((t) => <line key={t} x1={0} x2={plotW} y1={y(t)} y2={y(t)} className={t === 0 ? 'bars-base' : 'bars-grid'} />)}
            {hover !== null && <rect x={hover * band} y={TOP} width={band} height={plotH} className="bars-hover" />}
            {columns.map((c, i) => {
              let acc = 0;
              const x = i * band + (band - barW) / 2;
              return (
                <g key={i}>
                  {c.values.map((v, s) => {
                    if (!(v > 0)) return null;
                    const y0 = y(acc); acc += v; const y1 = y(acc);
                    const h = Math.max(1, y0 - y1);
                    const hatch = hatched[s];
                    return filled
                      ? <rect key={s} x={x} y={y1} width={barW} height={h} rx={Math.min(4, barW / 4)} fill={colors[s]} />
                      : <rect key={s} x={x + 1} y={y1 + 1} width={Math.max(0, barW - 2)} height={Math.max(0, h - 2)} fill={hatch ? 'url(#bars-hatch)' : 'none'} stroke={hatch ? 'var(--line-strong)' : colors[s]} strokeWidth={2} />;
                  })}
                </g>
              );
            })}
            {columns.map((c, i) => (i % every === 0 ? <text key={i} x={i * band + band / 2} y={height - 5} className="bars-x" textAnchor="middle">{c.label}</text> : null))}
          </svg>
          {tip && (
            <div className="chart-tip bars-tip" style={{ insetInlineStart: Math.min(Math.max(0, yWidth + hover! * band + band / 2 - 72), Math.max(0, width - 160)) }}>
              <strong>{tip.label}</strong>
              {names.length > 1 ? (
                <>
                  {names.map((name, s) => ({ name, s })).filter(({ s }) => tip.values[s] > 0).reverse().map(({ name, s }) => (
                    <div key={name} className="chart-tip-row"><span className="swatch" style={{ background: colors[s] }} />{name}<b>{format(tip.values[s])}</b></div>
                  ))}
                  <div className="chart-tip-row chart-tip-total">Total<b>{format(totals[hover!])}</b></div>
                </>
              ) : (
                <div className="chart-tip-row">{totals[hover!] === 0 ? `No ${unit ?? 'records'} observed` : <>{unit ?? names[0]}<b>{format(totals[hover!])}</b></>}</div>
              )}
            </div>
          )}
        </>
      )}
    </div>
  );
}

export function StackedDays({ rows, series, height = 240, compactValues, legendFirstOnTop, legendByTotal, format }: { rows: DayStack[]; series: StackSeries[]; height?: number; compactValues?: boolean; legendFirstOnTop?: boolean; legendByTotal?: boolean; format?: (n: number) => string }) {
  const columns = useMemo(() => rows.map((r) => ({ label: r.label, values: series.map((s) => Number(r[s.key] ?? 0) || 0) })), [rows, series]);
  const totals = new Map(series.map((s, i) => [s.key, columns.reduce((t, c) => t + c.values[i], 0)]));
  const legend = legendFirstOnTop ? [...series].reverse() : legendByTotal ? [...series].sort((a, b) => (totals.get(b.key) ?? 0) - (totals.get(a.key) ?? 0)) : series;
  return (
    <>
      <BarCore columns={columns} names={series.map((s) => s.label)} colors={series.map((s) => s.color)} hatched={series.map((s) => !!s.hatched)} height={height} format={format ?? (compactValues ? fmtCompact : fmtInt)} yWidth={format ? 48 : 40} />
      {/* The legend can list the top of the stack first, matching a ranked list beside it. */}
      <Legend items={legend} />
    </>
  );
}

export function ColumnChart({ points, tz, height = 200, unit = 'prompts' }: { points: Bucket[]; tz: string; height?: number; unit?: string }) {
  const columns = useMemo(() => points.map((p) => ({ label: fmtDay(p.iso, tz), values: [p.value] })), [points, tz]);
  return <BarCore columns={columns} names={[unit]} colors={['var(--accent)']} height={height} format={fmtCompact} filled unit={unit} yWidth={40} />;
}
