import { describe, expect, it } from 'vitest';
import { awaitingEvidence, costNotice, costPollInterval, fmtCoveredDay, fmtEta, IDLE_POLL_MS, parseCostProgress, POLL_MS, progressSignature, STALL_MS, type CostProgress } from './costProgress';

const NOW = Date.parse('2026-11-30T12:00:00Z');
const TZ = 'Europe/Zurich';
const base: CostProgress = {
  state: 'scanning', files_done: 1_234, files_total: 5_678, files_failed: 0, bytes_done: 10, bytes_total: 100,
  oldest_covered_at: '2026-11-12T08:00:00Z', turns_exactly_priced: 98_765, eta_seconds: 170,
};
const p = (over: Partial<CostProgress>): CostProgress => ({ ...base, ...over });

describe('parseCostProgress', () => {
  it('reads a service answer', () => {
    expect(parseCostProgress({ ...base })).toEqual(base);
  });
  it('treats anything that is not a progress object as missing', () => {
    expect(parseCostProgress(null)).toBeNull();
    expect(parseCostProgress('<!doctype html>')).toBeNull();
    expect(parseCostProgress([])).toBeNull();
    expect(parseCostProgress({ error: { code: 'not_found' } })).toBeNull();
  });
  it('drops malformed fields rather than inventing values', () => {
    const r = parseCostProgress({ state: 'scanning', files_done: -1, eta_seconds: 'soon', oldest_covered_at: 'yesterday' })!;
    expect(r.files_done).toBe(0);
    expect(r.eta_seconds).toBeNull();
    expect(r.oldest_covered_at).toBeNull();
  });
});

describe('fmtEta', () => {
  it.each([
    [10, 'under a minute'], [170, 'about 3 min'], [59 * 60, 'about 59 min'], [3_600, 'about 1 h'],
    [2 * 3_600 + 9 * 60, 'about 2 h 10 min'], [3 * 3_600 + 57 * 60, 'about 4 h'], [50 * 3_600, 'about 2 days'],
  ])('%i s reads %s', (s, text) => expect(fmtEta(s)).toBe(text));
});

describe('fmtCoveredDay', () => {
  it('omits the year when it is this year, in the chosen zone', () => {
    expect(fmtCoveredDay('2026-11-12T08:00:00Z', TZ, NOW)).toBe('12 Nov');
    // 23:30 UTC on the 11th is already the 12th in Zurich.
    expect(fmtCoveredDay('2026-11-11T23:30:00Z', TZ, NOW)).toBe('12 Nov');
  });
  it('names the year of an earlier year', () => {
    expect(fmtCoveredDay('2025-03-02T08:00:00Z', TZ, NOW)).toBe('2 Mar 2025');
  });
});

describe('costPollInterval', () => {
  it('polls while running and stops once done or when the route is missing', () => {
    expect(costPollInterval(p({ state: 'scanning' }))).toBe(POLL_MS);
    expect(costPollInterval(p({ state: 'pending' }))).toBe(POLL_MS);
    expect(costPollInterval(p({ state: 'retrying' }))).toBe(POLL_MS);
    expect(costPollInterval(p({ state: 'paused' }))).toBe(POLL_MS);
    expect(costPollInterval(p({ state: 'failed' }))).toBe(IDLE_POLL_MS);
    expect(costPollInterval(p({ state: 'complete' }))).toBe(false);
    expect(costPollInterval(p({ state: 'disabled' }))).toBe(false);
    expect(costPollInterval(null)).toBe(false);
    expect(costPollInterval(undefined)).toBe(false);
  });
});

describe('costNotice', () => {
  it('running: the covered day, filling in and the ETA, with files and exact turns', () => {
    const n = costNotice(base, TZ, NOW, NOW)!;
    expect(n.kind).toBe('scanning');
    expect(n.tone).toBe('progress');
    expect(n.title).toBe('Cost history: exact back to 12 Nov, filling in… (ETA about 3 min)');
    expect(n.facts).toEqual(['1,234 of 5,678 log files read', '98,765 turns exactly priced']);
    expect(n.detail).toBe('Costs before 12 Nov are shown as estimated until their logs are read.');
  });
  it('running before any file and without an ETA sample', () => {
    const n = costNotice(p({ oldest_covered_at: null, eta_seconds: null, files_done: 0 }), TZ, NOW, NOW)!;
    expect(n.title).toBe('Cost history: filling in…');
    expect(n.detail).toBe('Costs are shown as estimated until their logs are read.');
  });
  it('counts files that could not be read', () => {
    expect(costNotice(p({ files_failed: 1 }), TZ, NOW, NOW)!.facts).toContain('1 file could not be read');
  });
  it('done: nothing', () => {
    expect(costNotice(p({ state: 'complete' }), TZ, NOW, NOW)).toBeNull();
    expect(costNotice(p({ state: 'disabled' }), TZ, NOW, NOW)).toBeNull();
  });
  it('missing route: nothing', () => {
    expect(costNotice(null, TZ, NOW)).toBeNull();
    expect(costNotice(undefined, TZ, NOW)).toBeNull();
  });
  it('failed: says so plainly', () => {
    const n = costNotice(p({ state: 'failed' }), TZ, NOW, NOW)!;
    expect(n.kind).toBe('failed');
    expect(n.tone).toBe('warning');
    expect(n.title).toBe('Cost history: the scan could not start.');
  });
  it('retrying and paused are warnings, not progress', () => {
    expect(costNotice(p({ state: 'retrying' }), TZ, NOW, NOW)!.title).toBe('Cost history: exact back to 12 Nov; the last read failed, retrying.');
    expect(costNotice(p({ state: 'paused' }), TZ, NOW, NOW)!.title).toBe('Cost history: exact back to 12 Nov, paused.');
    expect(costNotice(p({ state: 'paused' }), TZ, NOW, NOW)!.tone).toBe('warning');
  });
  it('pending: waiting to start', () => {
    expect(costNotice(p({ state: 'pending' }), TZ, NOW, NOW)!.title).toBe('Cost history: waiting to start…');
  });
  it('stalled: a scan with no movement for five minutes', () => {
    expect(costNotice(base, TZ, NOW, NOW - STALL_MS + 1)!.kind).toBe('scanning');
    const n = costNotice(base, TZ, NOW, NOW - 7 * 60_000)!;
    expect(n.kind).toBe('stalled');
    expect(n.tone).toBe('warning');
    expect(n.title).toBe('Cost history: exact back to 12 Nov; no progress for 7 min.');
  });
  it('an unknown state is reported rather than hidden', () => {
    expect(costNotice(p({ state: 'mystery' }), TZ, NOW, NOW)!.title).toBe('Cost history: status not recognized.');
  });
});

describe('progressSignature', () => {
  it('changes with committed files or bytes, not with the ETA', () => {
    expect(progressSignature(base)).toBe(progressSignature(p({ eta_seconds: 5, turns_exactly_priced: 1 })));
    expect(progressSignature(base)).not.toBe(progressSignature(p({ bytes_done: 11 })));
    expect(progressSignature(base)).not.toBe(progressSignature(p({ files_done: 1_235 })));
    expect(progressSignature(null)).toBe('');
  });
});

describe('awaitingEvidence', () => {
  it('marks estimated turns older than the covered day while the scan runs', () => {
    expect(awaitingEvidence(base, '2026-11-01T00:00:00Z', 'estimated_tier')).toBe(true);
    expect(awaitingEvidence(base, '2026-11-20T00:00:00Z', 'estimated_tier')).toBe(false);
    expect(awaitingEvidence(base, '2026-11-01T00:00:00Z', 'priced')).toBe(false);
    expect(awaitingEvidence(p({ state: 'complete' }), '2026-11-01T00:00:00Z', 'estimated_cache_ttl')).toBe(false);
    expect(awaitingEvidence(null, '2026-11-01T00:00:00Z', 'estimated_tier')).toBe(false);
    expect(awaitingEvidence(p({ oldest_covered_at: null }), '2026-11-29T00:00:00Z', 'estimated_cache_ttl')).toBe(true);
  });
});
