import { ShareStrip, Unknown } from './ui';
import { COST_PARTS, fmtUsd, isLowerBound, type CostTotals } from '../lib/cost';
import { fmtInt } from '../lib/format';

export const SCOPE_NOTE = 'Estimated at public API list rates for standard global text tokens. Subscriptions, tool and storage charges, regional pricing and plan discounts are not included, so this is what the same tokens would cost on the API, not a bill.';

/** A cost figure: "≥" when turns were left out, a hatched gap when nothing could be priced, never $0 for unknown. */
export function Usd({ t, why }: { t: CostTotals; why?: string }) {
  if (t.usd === null) return <Unknown label={t.turns ? 'Not priced' : 'No turns'} why={why ?? (t.turns ? 'None of these turns could be priced.' : 'No provider turns in this scope.')} />;
  return (
    <span title={isLowerBound(t) ? `${fmtUsd(t.usd)} from ${fmtInt(t.priced + t.local + t.estimated)} priced turns; ${fmtInt(t.unpriced)} more could not be priced` : undefined}>
      {isLowerBound(t) && <span className="lower-bound"><span aria-hidden="true">≥</span><span className="sr-only">at least </span></span>}
      {fmtUsd(t.usd)}
    </span>
  );
}

/** Where a cost went, by the five priced parts, as one strip. */
export function PartsStrip({ t, label }: { t: CostTotals; label: string }) {
  return <ShareStrip label={label} format={fmtUsd} legend={5} items={COST_PARTS.map((p) => ({ key: p.key, text: p.label, label: p.label, value: t.parts[p.key] ?? 0, color: p.color }))} />;
}

