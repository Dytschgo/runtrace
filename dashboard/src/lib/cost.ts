import { isKnown } from './format';

/**
 * Model-turn cost, as the service prices it from a versioned catalog of public API list rates (docs/dashboard-contract.md,
 * "Model turn cost"). These are estimates of standard API token costs, never a bill: subscriptions, tool charges and plan
 * adjustments are not in them. A null is unknown, never $0.
 */

/** The five priced parts of a turn, in the order the service lists them. Reasoning is billed at the output rate. */
export const COST_PARTS = [
  { key: 'input', field: 'cost_input_usd', label: 'Input', color: 'oklch(0.86 0 none)' },
  { key: 'cached', field: 'cost_cached_input_usd', label: 'Cache reads', color: 'oklch(0.62 0.09 240)' },
  { key: 'write', field: 'cost_cache_write_usd', label: 'Cache writes', color: 'oklch(0.7 0.12 200)' },
  { key: 'output', field: 'cost_output_usd', label: 'Output', color: 'oklch(0.75 0.14 70)' },
  { key: 'reasoning', field: 'cost_reasoning_usd', label: 'Reasoning', color: 'oklch(0.68 0.15 30)' },
] as const;
export type CostPart = (typeof COST_PARTS)[number]['key'];

/** Every `cost_status` the service can give a turn, with what it means for the figure. */
export const COST_STATUS: Record<string, { label: string; priced: boolean; why: string }> = {
  priced: { label: 'Priced', priced: true, why: 'Complete token counts valued at the matching list rate.' },
  estimated_tier: { label: 'Estimated tier', priced: true, why: 'The model has a long-context rate and the turn could include a long request, so the long rate was applied.' },
  estimated_cache_ttl: { label: 'Estimated cache duration', priced: true, why: 'The cache-write rate depends on a duration the record does not establish, so the most observed duration was used.' },
  local: { label: 'Local model', priced: true, why: 'A model run on this machine has no provider token cost.' },
  no_usage: { label: 'No usage', priced: false, why: 'Token usage is missing, partial or inconsistent, so the turn cannot be priced.' },
  unpriced_model: { label: 'Unpriced model', priced: false, why: 'The model, or one of its token categories, has no public rate on that date.' },
  unknown_model: { label: 'Unknown model', priced: false, why: 'The turn names no usable model.' },
};

export interface CostTotals {
  /** Sum over priced, local and estimated turns; null when no turn has a cost. */
  usd: number | null;
  parts: Record<CostPart, number | null>;
  priced: number;
  local: number;
  estimated: number;
  /** Turns with no cost at all: no usage, unpriced or unknown model. */
  unpriced: number;
  /** Every turn the totals speak for. */
  turns: number;
}

const n = (v: unknown) => (isKnown(v) ? v : 0);

/**
 * Totals from any aggregate row (models, overview, activity/hourly, usage/*, a thread or project's data, a thread cost
 * summary). The service's `unpriced_turns` also counts the two estimate statuses, so they are taken back out here.
 */
export function readTotals(row: Record<string, unknown> | null | undefined): CostTotals {
  const r = row ?? {};
  const estimated = n(r.estimated_tier_turns) + n(r.estimated_cache_ttl_turns);
  const unpriced = Math.max(0, n(r.unpriced_turns) - estimated);
  const priced = n(r.priced_turns);
  const local = n(r.local_turns);
  const parts = Object.fromEntries(COST_PARTS.map((p) => [p.key, isKnown(r[p.field]) ? (r[p.field] as number) : null])) as Record<CostPart, number | null>;
  return { usd: isKnown(r.cost_usd) ? r.cost_usd : null, parts, priced, local, estimated, unpriced, turns: priced + local + estimated + unpriced };
}

/** Adds totals together; a sum of unknowns stays unknown. */
export function addTotals(list: CostTotals[]): CostTotals {
  const sum = (get: (t: CostTotals) => number | null) => {
    const known = list.map(get).filter(isKnown);
    return known.length ? known.reduce((a, b) => a + b, 0) : null;
  };
  return {
    usd: sum((t) => t.usd),
    parts: Object.fromEntries(COST_PARTS.map((p) => [p.key, sum((t) => t.parts[p.key])])) as Record<CostPart, number | null>,
    priced: list.reduce((a, t) => a + t.priced, 0),
    local: list.reduce((a, t) => a + t.local, 0),
    estimated: list.reduce((a, t) => a + t.estimated, 0),
    unpriced: list.reduce((a, t) => a + t.unpriced, 0),
    turns: list.reduce((a, t) => a + t.turns, 0),
  };
}

/** Whether a total leaves turns out, so it is a lower bound and reads "≥". */
export const isLowerBound = (t: CostTotals) => t.usd !== null && t.unpriced > 0;

/** Dollars: cents from a dollar up, more digits below, so a tenth of a cent never reads as $0.00. */
export function fmtUsd(v: number): string {
  const a = Math.abs(v);
  if (a === 0) return '$0';
  if (a >= 1000) return `$${Math.round(v).toLocaleString('en-US')}`;
  if (a >= 1) return `$${v.toFixed(2)}`;
  if (a >= 0.01) return `$${v.toFixed(3).replace(/0$/, '')}`;
  return `$${v.toPrecision(2)}`;
}

/** The part that cost the most, or null when nothing was priced. */
export function largestPart(t: Pick<CostTotals, 'parts'>): CostPart | null {
  let best: CostPart | null = null;
  for (const p of COST_PARTS) if ((t.parts[p.key] ?? 0) > 0 && (best === null || (t.parts[p.key] ?? 0) > (t.parts[best] ?? 0))) best = p.key;
  return best;
}

const PART_WORDS: Record<CostPart, string> = {
  input: 'long prompts (fresh input)',
  cached: 'cache reads',
  write: 'cache writes',
  output: 'long answers (output)',
  reasoning: 'reasoning',
};

/** One row of GET /threads/{id}/cost: a turn with its cost, a tool call, or a run with its attempts. */
export interface ThreadCostRow {
  kind: string;
  id: string;
  run_id: string | null;
  occurred_at: string;
  status: string | null;
  model: string | null;
  attempt_ordinal: number | null;
  tool_name: string | null;
  attempts: { coverage?: string; observed?: number; reattempts?: number; steering_restarts?: number } | null;
  cost_usd: number | null;
  turn_cost: Record<string, unknown> | null;
}
export interface ThreadCost { data: ThreadCostRow[]; summary: Record<string, unknown> | null; limit?: number }

export interface CostTurn { id: string; at: string; model: string | null; usd: number | null; status: string; run: string | null; attempt: number | null; totals: CostTotals; part: CostPart | null }

const pctText = (r: number) => `${Math.round(r * 100)}%`;
const WORDS = ['zero', 'one', 'two', 'three', 'four', 'five', 'six', 'seven', 'eight', 'nine', 'ten'];
/** Small counts as words, so a sentence can start with one. */
const count = (k: number) => WORDS[k] ?? String(k);
const capital = (w: string) => w.charAt(0).toUpperCase() + w.slice(1);
const turnsText = (k: number) => (k === 1 ? '1 turn' : `${k} turns`);

/** The turns of a thread cost answer, most expensive first. */
export function costTurns(rows: ThreadCostRow[]): CostTurn[] {
  return rows.filter((r) => r.kind === 'model_turn').map((r) => {
    const totals = readTotals({ ...(r.turn_cost ?? {}), cost_usd: r.cost_usd ?? r.turn_cost?.cost_usd });
    return { id: r.id, at: r.occurred_at, model: r.model, usd: totals.usd, status: String(r.turn_cost?.cost_status ?? 'no_usage'), run: r.run_id, attempt: r.attempt_ordinal, totals, part: largestPart(totals) };
  }).sort((a, b) => (b.usd ?? -1) - (a.usd ?? -1));
}

export interface CostStory {
  /** Exactly two plain sentences, built from the numbers by a fixed template. */
  text: string;
  total: number | null;
  atLeast: boolean;
  /** The few turns that made most of the cost, for the list beside the sentences. */
  drivers: CostTurn[];
  retryUsd: number | null;
  retries: number;
  partial: boolean;
}

/**
 * "Why was this expensive?" in two sentences, from GET /threads/{id}/cost. A fixed template over the data, never a
 * language model, so the same thread always reads the same way. The first sentence names what drove the total (the
 * fewest turns making up most of it, their model and the part they paid for); the second names retries when the record
 * shows any, otherwise what the total leaves out or how tools fed it.
 */
export function explainThreadCost(answer: ThreadCost): CostStory {
  const summary = readTotals(answer.summary);
  const turns = costTurns(answer.data);
  const priced = turns.filter((t) => isKnown(t.usd) && t.usd > 0);
  const total = summary.usd ?? (priced.length ? priced.reduce((a, t) => a + (t.usd ?? 0), 0) : null);
  const atLeast = summary.unpriced > 0;
  const partial = answer.data.length >= (answer.limit ?? Infinity);
  const money = total === null ? null : `${atLeast ? 'cost of at least ' : ''}${fmtUsd(total)}`;

  // Retries: turns of an attempt after the first, or runs the record says were attempted again.
  const retryTurns = turns.filter((t) => (t.attempt ?? 1) > 1);
  const retriedRuns = new Map(answer.data.filter((r) => r.kind === 'run' && (r.attempts?.reattempts ?? 0) > 0).map((r) => [r.id, r.attempts?.reattempts ?? 0]));
  const retries = retryTurns.length ? new Set(retryTurns.map((t) => `${t.run}|${t.attempt}`)).size : [...retriedRuns.values()].reduce((a, b) => a + b, 0);
  const retryUsd = retryTurns.length
    ? retryTurns.reduce((a, t) => a + (t.usd ?? 0), 0)
    : retriedRuns.size ? turns.filter((t) => t.run && retriedRuns.has(t.run)).reduce((a, t) => a + (t.usd ?? 0), 0) : null;

  if (total === null || !priced.length) {
    const first = summary.turns
      ? `None of this thread's ${turnsText(summary.turns)} could be priced, so its cost is not known.`
      : 'This thread has no provider turns in this scope, so it has no model cost.';
    const second = summary.turns ? `${unpricedWhy(turns)}` : 'Tool calls carry no price of their own.';
    return { text: `${first} ${second}`, total, atLeast, drivers: [], retryUsd, retries, partial };
  }

  // The fewest turns that make up at least half of the total.
  const drivers: CostTurn[] = [];
  let acc = 0;
  for (const t of priced) { drivers.push(t); acc += t.usd ?? 0; if (acc >= total * 0.5) break; }
  const share = total > 0 ? acc / total : 0;
  const models = new Map<string, number>();
  for (const t of drivers) models.set(t.model ?? 'an unnamed model', (models.get(t.model ?? 'an unnamed model') ?? 0) + (t.usd ?? 0));
  const [topModel] = [...models.entries()].sort((a, b) => b[1] - a[1])[0];
  const part = largestPart({ parts: Object.fromEntries(COST_PARTS.map((p) => [p.key, drivers.reduce((a, t) => a + (t.totals.parts[p.key] ?? 0), 0)])) as Record<CostPart, number | null> });
  const partText = part ? `, mostly ${PART_WORDS[part]}` : '';
  let first: string;
  if (priced.length === 1) first = `All of this thread's priced cost, ${total === null ? '' : fmtUsd(total)}, came from one turn of ${topModel}${partText}.`;
  else if (drivers.length <= 3 && drivers.length < priced.length) first = `Most of this thread's ${money} came from ${turnsText(drivers.length)} of ${models.size === 1 ? topModel : `${topModel} and others`} (${pctText(share)})${partText}.`;
  else {
    const byModel = new Map<string, number>();
    for (const t of priced) byModel.set(t.model ?? 'an unnamed model', (byModel.get(t.model ?? 'an unnamed model') ?? 0) + (t.usd ?? 0));
    const [m, v] = [...byModel.entries()].sort((a, b) => b[1] - a[1])[0];
    const all = largestPart({ parts: Object.fromEntries(COST_PARTS.map((p) => [p.key, priced.reduce((a, t) => a + (t.totals.parts[p.key] ?? 0), 0)])) as Record<CostPart, number | null> });
    first = `This thread's ${money} is spread over ${turnsText(priced.length)}; ${m} took ${pctText(v / total)}${all ? `, mostly ${PART_WORDS[all]}` : ''}.`;
  }

  let second: string;
  if (retries > 0 && retryUsd !== null && retryUsd > 0) {
    second = retryTurns.length
      ? `${retries === 1 ? 'One retry' : `${capital(count(retries))} retries`} of the same run added ${fmtUsd(retryUsd)}.`
      : `${retriedRuns.size === 1 ? 'One run was' : `${retriedRuns.size} runs were`} attempted again (${retries === 1 ? '1 extra attempt' : `${retries} extra attempts`}), and ${retriedRuns.size === 1 ? 'its' : 'their'} turns cost ${fmtUsd(retryUsd)} in all.`;
  } else if (summary.unpriced > 0) {
    second = `${summary.unpriced === 1 ? 'One more turn' : `${capital(count(summary.unpriced))} more turns`} could not be priced (${unpricedReason(turns)}), so the real figure is higher.`;
  } else {
    const tools = answer.data.filter((r) => r.kind === 'tool');
    const byTool = new Map<string, number>();
    for (const t of tools) byTool.set(t.tool_name ?? 'unnamed', (byTool.get(t.tool_name ?? 'unnamed') ?? 0) + 1);
    const top = [...byTool.entries()].sort((a, b) => b[1] - a[1])[0];
    second = tools.length
      ? `No retries were recorded; its ${tools.length === 1 ? 'tool call' : `${tools.length} tool calls`} (most often ${top[0]}) are not billed themselves but feed each later turn's input.`
      : 'No retries or tool calls were recorded, so the cost is the turns alone.';
  }
  return { text: `${first} ${second}`, total, atLeast, drivers, retryUsd, retries, partial };
}

function unpricedReason(turns: CostTurn[]): string {
  const counts = new Map<string, number>();
  for (const t of turns) if (!COST_STATUS[t.status]?.priced) counts.set(t.status, (counts.get(t.status) ?? 0) + 1);
  const [status] = [...counts.entries()].sort((a, b) => b[1] - a[1])[0] ?? ['no_usage'];
  return status === 'unpriced_model' ? 'no public rate for the model' : status === 'unknown_model' ? 'no model recorded' : 'usage missing or incomplete';
}

function unpricedWhy(turns: CostTurn[]): string {
  const r = unpricedReason(turns);
  return `The main reason is ${r}; tool calls carry no price of their own.`;
}
