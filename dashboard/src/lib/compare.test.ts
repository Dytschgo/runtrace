import { describe, expect, it } from 'vitest';
import { compareRows, signed, type Comparison, type Run } from './compare';

const run = (patch: Partial<Run> = {}): Run => ({
  id: 'a', instance_id: 'local', title: 'Run', started_at: '2026-11-02T12:00:00Z', harness: 'codex', models: [],
  turns: 2, turns_with_usage: 2, timed_turns: 2, unpriced_turns: 2, estimated_tier_turns: 1, estimated_cache_ttl_turns: 1, sub_agents: 0,
  input_tokens: 10_000, cached_input_tokens: 8_000, uncached_input_tokens: 2_000, output_tokens: 500,
  cost_usd: 0.5, working_ms: 60_000, tool_calls: 9, failed_tool_calls: 0,
  file_reads: { count: 8, estimated: true, shell_calls: 9, shell_calls_without_text: 0 }, ...patch,
});
const rowOf = (c: Comparison, key: string) => compareRows(c).find((r) => r.key === key)!;

describe('compareRows', () => {
  it('shows fewer reads beside more uncached input', () => {
    const c: Comparison = {
      data: [run(), run({ uncached_input_tokens: 4_000, file_reads: { count: 3, estimated: true, shell_calls: 4, shell_calls_without_text: 0 } })],
      change: { uncached_input_tokens: 2_000, file_reads: -5 }, tools: [],
    };
    expect(rowOf(c, 'uncached_input_tokens').change).toBe('+2,000');
    expect(rowOf(c, 'file_reads')).toMatchObject({ label: 'File reads (estimate)', change: '−5', cells: [{ text: '8' }, { text: '3' }] });
  });

  it('marks partly recorded values and leaves their difference unknown', () => {
    const c: Comparison = { data: [run(), run({ turns_with_usage: 1, cost_usd: null })], change: { uncached_input_tokens: null, cost_usd: null }, tools: [] };
    expect(rowOf(c, 'uncached_input_tokens')).toMatchObject({ change: null, cells: [{ atLeast: false }, { text: '2,000', atLeast: true }] });
    // An estimated price is a price, so it does not make the cost a lower bound.
    expect(rowOf(c, 'cost_usd').cells).toEqual([{ text: '$0.50', atLeast: false }, { text: null, atLeast: false }]);
  });
});

describe('signed', () => {
  it('keeps zero apart from unknown', () => {
    expect(signed(0, String)).toBe('Same');
    expect(signed(null, String)).toBeNull();
  });
});
