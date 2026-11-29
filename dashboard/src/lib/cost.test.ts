import { describe, expect, it } from 'vitest';
import { addTotals, explainThreadCost, fmtUsd, isLowerBound, readTotals, type ThreadCostRow } from './cost';

const turn = (id: string, usd: number | null, over: Partial<ThreadCostRow> = {}, parts: Record<string, number> = {}): ThreadCostRow => ({
  kind: 'model_turn', id, run_id: 'run-1', occurred_at: '2026-11-07T10:00:00Z', status: 'completed', model: 'gpt-6.1-sol', attempt_ordinal: null, tool_name: null, attempts: null,
  cost_usd: usd,
  turn_cost: { cost_usd: usd, cost_status: usd === null ? 'unpriced_model' : 'priced', cost_input_usd: parts.input ?? usd, cost_cached_input_usd: parts.cached ?? 0, cost_cache_write_usd: parts.write ?? 0, cost_output_usd: parts.output ?? 0, cost_reasoning_usd: parts.reasoning ?? 0 },
  ...over,
});
const tool = (name: string): ThreadCostRow => ({ kind: 'tool', id: `t-${Math.random()}`, run_id: 'run-1', occurred_at: '2026-11-07T10:00:00Z', status: 'completed', model: null, attempt_ordinal: null, tool_name: name, attempts: null, cost_usd: null, turn_cost: null });
const sentences = (text: string) => text.split(/(?<=\.)\s+(?=[A-Z0-9])/).length;

describe('cost totals', () => {
  it('takes the estimate statuses back out of the unpriced count and keeps nulls unknown', () => {
    const t = readTotals({ cost_usd: 4.5, cost_input_usd: 3, cost_output_usd: null, priced_turns: 3, local_turns: 1, estimated_tier_turns: 1, estimated_cache_ttl_turns: 2, unpriced_turns: 5 });
    expect(t).toMatchObject({ usd: 4.5, priced: 3, local: 1, estimated: 3, unpriced: 2, turns: 9 });
    expect(t.parts.output).toBeNull();
    expect(isLowerBound(t)).toBe(true);
    expect(readTotals(null).usd).toBeNull();
  });
  it('adds totals, and a sum of unknowns stays unknown', () => {
    const sum = addTotals([readTotals({ cost_usd: 1, priced_turns: 1 }), readTotals({ cost_usd: null, unpriced_turns: 2 })]);
    expect(sum).toMatchObject({ usd: 1, priced: 1, unpriced: 2 });
    expect(addTotals([readTotals({ cost_usd: null })]).usd).toBeNull();
  });
  it('formats dollars so a small cost never reads as zero', () => {
    expect(fmtUsd(4.123)).toBe('$4.12');
    expect(fmtUsd(0.25)).toBe('$0.25');
    expect(fmtUsd(0.0042)).toBe('$0.0042');
    expect(fmtUsd(1234.5)).toBe('$1,235');
    expect(fmtUsd(0)).toBe('$0');
  });
});

describe('why was this expensive', () => {
  it('names the few turns, their model and share, then the retries, in two sentences', () => {
    const data = [
      turn('a', 1.4, { attempt_ordinal: 1 }, { input: 1.1, output: 0.3 }),
      turn('b', 1.0, { attempt_ordinal: 1 }, { input: 0.8, output: 0.2 }),
      turn('c', 0.3, { model: 'claude-opus-5-5' }),
      turn('d', 0.2), turn('e', 0.12),
      turn('f', 0.9, { attempt_ordinal: 2, run_id: 'run-1' }), turn('g', 0.2, { attempt_ordinal: 3, run_id: 'run-1' }),
    ];
    const s = explainThreadCost({ data, summary: { cost_usd: 4.12, priced_turns: 7, unpriced_turns: 0 } });
    expect(s.text).toBe("Most of this thread's $4.12 came from 2 turns of gpt-6.1-sol (58%), mostly long prompts (fresh input). Two retries of the same run added $1.10.");
    expect(sentences(s.text)).toBe(2);
    expect(s.drivers.map((d) => d.id)).toEqual(['a', 'b']);
  });
  it('says the total is a lower bound and why when turns could not be priced', () => {
    const data = [turn('a', 0.5, {}, { output: 0.4, input: 0.1 }), turn('b', 0.2), turn('c', 0.1), turn('x', null), turn('y', null)];
    const s = explainThreadCost({ data, summary: { cost_usd: 0.8, priced_turns: 3, unpriced_turns: 2 } });
    expect(s.atLeast).toBe(true);
    expect(s.text).toBe("Most of this thread's cost of at least $0.80 came from 1 turn of gpt-6.1-sol (63%), mostly long answers (output). Two more turns could not be priced (no public rate for the model), so the real figure is higher.");
    expect(sentences(s.text)).toBe(2);
  });
  it('reads a cost spread over many turns and mentions the tools that fed it', () => {
    const data = [...Array.from({ length: 8 }, (_, i) => turn(`t${i}`, 0.1)), tool('command_execution'), tool('command_execution'), tool('file_change')];
    const s = explainThreadCost({ data, summary: { cost_usd: 0.8, priced_turns: 8, unpriced_turns: 0 } });
    expect(s.text).toBe("This thread's $0.80 is spread over 8 turns; gpt-6.1-sol took 100%, mostly long prompts (fresh input). No retries were recorded; its 3 tool calls (most often command_execution) are not billed themselves but feed each later turn's input.");
    expect(sentences(s.text)).toBe(2);
  });
  it('uses run attempts when turns carry no attempt number', () => {
    const run: ThreadCostRow = { ...tool('x'), kind: 'run', id: 'run-1', tool_name: null, attempts: { coverage: 'complete', observed: 3, reattempts: 2 } };
    const s = explainThreadCost({ data: [turn('a', 1), turn('b', 0.5, { run_id: 'run-2' }), run], summary: { cost_usd: 1.5, priced_turns: 2 } });
    expect(s.text).toContain('One run was attempted again (2 extra attempts), and its turns cost $1.00 in all.');
  });
  it('never makes up a cost when nothing could be priced', () => {
    const s = explainThreadCost({ data: [turn('x', null), turn('y', null)], summary: { cost_usd: null, priced_turns: 0, unpriced_turns: 2 } });
    expect(s.total).toBeNull();
    expect(s.text).toBe("None of this thread's 2 turns could be priced, so its cost is not known. The main reason is no public rate for the model; tool calls carry no price of their own.");
  });
});
