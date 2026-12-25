import { fmtUsd, readTotals } from './cost';
import { fmtCompact, fmtDuration, fmtInt, isKnown } from './format';

export interface RunId { id: string; instance: string | null }

/** One run as `compare/threads` answers it. Null means not recorded, never zero. */
export interface Run {
  id: string; instance_id: string; title: string | null; started_at: string; harness: string | null; models: string[];
  turns: number; turns_with_usage: number; timed_turns: number; unpriced_turns: number; estimated_tier_turns: number; estimated_cache_ttl_turns: number; sub_agents: number;
  input_tokens: number | null; cached_input_tokens: number | null; uncached_input_tokens: number | null; output_tokens: number | null;
  cost_usd: number | null; working_ms: number | null; tool_calls: number; failed_tool_calls: number;
  file_reads: { count: number | null; estimated: boolean; shell_calls: number; shell_calls_without_text: number };
}
export interface Comparison {
  data: [Run, Run];
  change: Record<string, number | null>;
  tools: { name: string; first: number; second: number; change: number }[];
}

export interface CompareCell { text: string | null; atLeast: boolean }
export interface CompareRow { key: string; label: string; why?: string; cells: [CompareCell, CompareCell]; change: string | null }

/** A difference with its sign, so "more" and "less" never depend on colour. */
export function signed(v: number | null | undefined, format: (n: number) => string): string | null {
  if (!isKnown(v)) return null;
  return v === 0 ? 'Same' : `${v > 0 ? '+' : '−'}${format(Math.abs(v))}`;
}

const METRICS: { key: string; label: string; why?: string; format: (n: number) => string; read: (r: Run) => number | null; partial: (r: Run) => boolean }[] = [
  { key: 'uncached_input_tokens', label: 'Uncached input', why: 'Input the provider did not read from its cache, with cache writes.', format: fmtCompact, read: (r) => r.uncached_input_tokens, partial: (r) => r.turns_with_usage < r.turns },
  { key: 'cached_input_tokens', label: 'Cached input', format: fmtCompact, read: (r) => r.cached_input_tokens, partial: (r) => r.turns_with_usage < r.turns },
  { key: 'output_tokens', label: 'Output', format: fmtCompact, read: (r) => r.output_tokens, partial: (r) => r.turns_with_usage < r.turns },
  { key: 'cost_usd', label: 'Estimated cost', why: 'At public API list prices.', format: fmtUsd, read: (r) => r.cost_usd, partial: (r) => readTotals({ ...r }).unpriced > 0 },
  { key: 'working_ms', label: 'Working time', why: 'The time its turns ran, without the pauses between them.', format: fmtDuration, read: (r) => r.working_ms, partial: (r) => r.timed_turns < r.turns },
  { key: 'turns', label: 'Turns', format: fmtInt, read: (r) => r.turns, partial: () => false },
  { key: 'tool_calls', label: 'Tool calls', format: fmtInt, read: (r) => r.tool_calls, partial: () => false },
  { key: 'failed_tool_calls', label: 'Failed tool calls', format: fmtInt, read: (r) => r.failed_tool_calls, partial: () => false },
  { key: 'file_reads', label: 'File reads', format: fmtInt, read: (r) => r.file_reads.count, partial: (r) => r.file_reads.shell_calls_without_text > 0 },
  { key: 'sub_agents', label: 'Sub-agents started', why: 'Tokens and cost of separate sub-agent threads are not included above.', format: fmtInt, read: (r) => r.sub_agents, partial: () => false },
];

export function compareRows({ data, change }: Comparison): CompareRow[] {
  const estimated = data.some((r) => r.file_reads.estimated);
  return METRICS.map((m) => ({
    key: m.key,
    label: m.key === 'file_reads' && estimated ? 'File reads (estimate)' : m.label,
    why: m.key === 'file_reads' && estimated ? 'Counted from shell commands such as cat, sed and Get-Content, because agents like Codex have no separate read tool.' : m.why,
    cells: data.map((r) => {
      const v = m.read(r);
      return { text: isKnown(v) ? m.format(v) : null, atLeast: isKnown(v) && m.partial(r) };
    }) as CompareRow['cells'],
    change: signed(change[m.key], m.format),
  }));
}
