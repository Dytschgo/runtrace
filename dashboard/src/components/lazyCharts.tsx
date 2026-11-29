import { lazy, Suspense, type ComponentProps } from 'react';
import type * as Charts from './charts';

/**
 * The area chart still comes from the chart library, which is about a third of the dashboard's script, so it is loaded
 * only when one is drawn. Until it arrives the chart holds its height, so nothing around it moves.
 */
const LazyActivityChart = lazy(() => import('./charts').then((m) => ({ default: m.ActivityChart })));

export function ActivityChart(props: ComponentProps<typeof Charts.ActivityChart>) {
  return <Suspense fallback={<div className="chart skeleton" style={{ blockSize: props.height ?? 240 }} role="status" aria-label="Loading chart" />}><LazyActivityChart {...props} /></Suspense>;
}
