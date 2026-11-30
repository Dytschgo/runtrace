// The service's usage rollups (usage/harnesses, usage/series, usage/threads) worked out from mocked provider-turn rows,
// for browser tests that replace the API. It sums exactly what crates/core/src/analytics/usage.rs sums, so a page reads
// the same numbers from these as from the turns themselves.

interface TurnEntity { instance_id: string; thread_id: string; project_id: string; occurred_at: string; data: Record<string, unknown> }

const FIELDS = ['total_tokens', 'input_tokens', 'uncached_input_tokens', 'cached_input_tokens', 'cache_write_tokens', 'output_tokens', 'reasoning_tokens'] as const;
const num = (v: unknown) => (typeof v === 'number' && Number.isFinite(v) ? v : null);
const family = (model: string | null, driver: string | null) => {
  if (model) return /^(gpt|codex|o[0-9]|chatgpt)/i.test(model) ? 'openai' : /claude/i.test(model) ? 'anthropic' : /grok/i.test(model) ? 'xai' : /muse|llama/i.test(model) ? 'meta' : /gemini/i.test(model) ? 'google' : /qwen/i.test(model) ? 'qwen' : 'other';
  if (!driver) return null;
  return ({ codex: 'openai', claudeAgent: 'anthropic', claude: 'anthropic', grok: 'xai', muse: 'meta', gemini: 'google', antigravity: 'google' } as Record<string, string>)[driver] ?? 'other';
};

function totals(rows: TurnEntity[]) {
  const out: Record<string, unknown> = { records: 0, turns: 0, turns_with_usage: 0, parts_only_records: 0, first_at: null, last_at: null, cost_usd: null, costed_turns: 0 };
  const reported: Record<string, number> = {}, reportedTurns: Record<string, number> = {}, complete: Record<string, number | null> = {};
  for (const f of FIELDS) { out[f] = null; reported[f] = 0; reportedTurns[f] = 0; complete[f] = null; }
  for (const r of rows) {
    const d = r.data;
    const log = d.usage_source === 'session_log';
    const total = d.usage_status === 'complete' || d.usage_status === undefined ? num(d.total_tokens) : null;
    const input = num(d.input_tokens);
    const values: Record<string, number | null> = {
      total_tokens: total, input_tokens: input, cached_input_tokens: num(d.cached_input_tokens), cache_write_tokens: num(d.cache_write_tokens),
      output_tokens: num(d.output_tokens), reasoning_tokens: num(d.reasoning_tokens),
      uncached_input_tokens: input === null ? null : Math.max(0, input - (num(d.cached_input_tokens) ?? 0) - (num(d.cache_write_tokens) ?? 0)),
    };
    out.records = (out.records as number) + 1;
    if (!log) out.turns = (out.turns as number) + 1;
    const any = [values.input_tokens, values.cached_input_tokens, values.output_tokens, values.reasoning_tokens, total].some((v) => v !== null);
    if (!log && any) out.turns_with_usage = (out.turns_with_usage as number) + 1;
    if (total === null && (any || values.cache_write_tokens !== null)) out.parts_only_records = (out.parts_only_records as number) + 1;
    for (const f of FIELDS) {
      const v = values[f];
      if (v === null) continue;
      out[f] = ((out[f] as number | null) ?? 0) + v;
      reported[f] += 1;
      if (!log) reportedTurns[f] += 1;
      if (total !== null) complete[f] = (complete[f] ?? 0) + v;
    }
    if (!out.first_at || r.occurred_at < (out.first_at as string)) out.first_at = r.occurred_at;
    if (!out.last_at || r.occurred_at > (out.last_at as string)) out.last_at = r.occurred_at;
  }
  return { ...out, reported, reported_turns: reportedTurns, complete_parts: complete };
}

const envelope = (data: unknown[]) => ({ data, capture_quality: 'partial', limit: 100, offset: 0, timezone: 'UTC', null_semantics: 'null means unavailable, never zero' });

/** The answer the service would give for `route`, or undefined when the route is not a usage rollup. */
export function rollup(route: string, url: URL, rows: TurnEntity[]) {
  if (!['usage/harnesses', 'usage/series', 'usage/threads'].includes(route)) return undefined;
  const q = url.searchParams;
  const since = q.get('since'), until = q.get('until');
  const driver = (r: TurnEntity) => (typeof r.data.provider === 'string' && r.data.provider ? r.data.provider : null);
  const model = (r: TurnEntity) => (typeof r.data.model === 'string' && r.data.model ? r.data.model : null);
  const inside = rows.filter((r) => (!since || Date.parse(r.occurred_at) >= Date.parse(since)) && (!until || Date.parse(r.occurred_at) <= Date.parse(until))
    && (!q.get('model') || model(r) === q.get('model')) && (!q.get('harness') || driver(r) === q.get('harness'))
    && (!q.get('provider') || family(model(r), driver(r)) === q.get('provider')) && (!q.get('project') || r.project_id === q.get('project')));
  const groups = new Map<string, { key: Record<string, unknown>; rows: TurnEntity[] }>();
  const add = (id: string, key: Record<string, unknown>, r: TurnEntity) => { const g = groups.get(id) ?? { key, rows: [] }; g.rows.push(r); groups.set(id, g); };
  for (const r of inside) {
    if (route === 'usage/harnesses') add(driver(r) ?? 'not-recorded', { harness: driver(r) ?? 'not-recorded' }, r);
    else if (route === 'usage/threads') add(`${r.instance_id}|${r.thread_id}`, { instance_id: r.instance_id, thread_id: r.thread_id }, r);
    else {
      const size = Number(q.get('bucket_minutes') ?? 1440) * 60_000;
      const anchor = Number(q.get('bucket_offset_minutes') ?? (size === 10080 * 60_000 ? 4 * 1440 : 0)) * 60_000;
      const at = Date.parse(r.occurred_at);
      const bucket = Math.floor((at - anchor) / size) * size + anchor;
      const by = q.get('group_by') ?? 'model';
      const group = by === 'harness' ? driver(r) ?? 'not-recorded' : by === 'provider' ? family(model(r), driver(r)) ?? 'not-recorded' : by === 'project' ? r.project_id || 'none' : model(r) ?? 'not-recorded';
      add(`${bucket}|${group}`, { bucket_ms: bucket, group }, r);
    }
  }
  const data = [...groups.values()].map((g) => ({ ...g.key, ...totals(g.rows) }));
  if (route === 'usage/harnesses') data.sort((a, b) => (b.turns as number) - (a.turns as number) || String(a.harness).localeCompare(String(b.harness)));
  if (route === 'usage/series') data.sort((a, b) => (a.bucket_ms as number) - (b.bucket_ms as number) || String(a.group).localeCompare(String(b.group)));
  if (route === 'usage/threads') data.sort((a, b) => String(b.last_at).localeCompare(String(a.last_at)));
  return envelope(data);
}
