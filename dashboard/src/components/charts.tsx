import { useMemo, useRef, useState, type KeyboardEvent } from 'react';
import { Area, AreaChart, CartesianGrid, ResponsiveContainer, Tooltip, XAxis, YAxis } from 'recharts';
import type { Bucket, DayStack, Heatmap as HeatmapData, Series } from '../lib/analytics';
import { fmtCompact, fmtDay, fmtInt, fmtShortDateTime } from '../lib/format';
import { OTHER_COLOR, seriesColor } from '../lib/modelColors';

export { OTHER_COLOR, seriesColor };
import { Legend } from './legend';
import type { StackSeries } from './legend';
export type { StackSeries };

const axisTick = { fill: 'var(--ink-3)', fontSize: 11 };

interface TipPayload { name?: string; value?: number; color?: string; payload?: Record<string, unknown> }
function ChartTip({ active, payload, title, unit, compact, format }: { active?: boolean; payload?: readonly TipPayload[]; title?: (p: Record<string, unknown>) => string; unit?: string; compact?: boolean; format?: (n: number) => string }) {
  if (!active || !payload?.length) return null;
  const show = format ?? (compact ? fmtCompact : fmtInt);
  const row = payload[0].payload ?? {};
  const items = payload.filter((p) => (p.value ?? 0) > 0);
  const total = payload.reduce((s, p) => s + (p.value ?? 0), 0);
  return (
    <div className="chart-tip">
      <strong>{title?.(row)}</strong>
      {payload.length > 1 ? (
        <>
          {[...items].reverse().map((p) => (
            <div key={p.name} className="chart-tip-row"><span className="swatch" style={{ background: p.color }} />{p.name}<b>{show(p.value ?? 0)}</b></div>
          ))}
          <div className="chart-tip-row chart-tip-total">Total<b>{show(total)}</b></div>
        </>
      ) : (
        <div className="chart-tip-row">{total === 0 ? `No ${unit ?? 'records'} observed` : <>{unit ?? 'Records'}<b>{show(total)}</b></>}</div>
      )}
    </div>
  );
}

export function ActivityChart({ series, tz, height = 240, unit = 'prompts' }: { series: Series; tz: string; height?: number; unit?: string }) {
  const data = useMemo(() => series.points.map((p: Bucket) => ({ ...p })), [series]);
  const isHour = series.unit === 'hour';
  const tick = (iso: string) => (isHour ? fmtShortDateTime(iso, tz) : fmtDay(iso, tz));
  const byDay = isHour && series.points.length > 48;
  const axisTickLabel = (iso: string) => (byDay ? fmtDay(iso, tz) : tick(iso));
  // Hours labelled by their day get one tick per day, so the same date is never written twice.
  const dayTicks = useMemo(() => (byDay ? series.points.filter((p: Bucket, i: number, all: Bucket[]) => !i || fmtDay(p.iso, tz) !== fmtDay(all[i - 1].iso, tz)).map((p: Bucket) => p.iso) : undefined), [byDay, series, tz]);
  return (
    <div className="chart" style={{ blockSize: height }}>
      <ResponsiveContainer width="100%" height="100%">
        <AreaChart data={data} margin={{ top: 8, right: 8, left: 0, bottom: 0 }}>
          <CartesianGrid stroke="var(--line)" vertical={false} />
          <XAxis dataKey="iso" ticks={dayTicks} tickFormatter={axisTickLabel} minTickGap={72} tick={axisTick} axisLine={{ stroke: 'var(--line-strong)' }} tickLine={false} />
          <YAxis allowDecimals={false} width={36} tick={axisTick} axisLine={false} tickLine={false} tickFormatter={fmtCompact} />
          <Tooltip cursor={{ stroke: 'var(--line-strong)' }} content={<ChartTip unit={unit} title={(p) => tick(String(p.iso))} />} isAnimationActive={false} />
          <Area type="linear" dataKey="value" name={unit} stroke="var(--accent)" strokeWidth={2} fill="var(--accent)" fillOpacity={0.1} isAnimationActive={false} activeDot={{ r: 4, stroke: 'var(--bg)', strokeWidth: 2, fill: 'var(--accent)' }} />
        </AreaChart>
      </ResponsiveContainer>
    </div>
  );
}

export { Legend };

export { ActivityHeatmap } from './heatmap';
