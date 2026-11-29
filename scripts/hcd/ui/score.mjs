// Scores one run directory: node score.mjs <runDir>. Prints the four sub-scores, their mean and M8, and writes summary.json.
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const median = (xs) => {
  const s = [...xs].sort((a, b) => a - b);
  if (!s.length) return null;
  return s.length % 2 ? s[(s.length - 1) / 2] : (s[s.length / 2 - 1] + s[s.length / 2]) / 2;
};
const mean = (xs) => xs.reduce((a, b) => a + b, 0) / xs.length;
const round = (x, d = 1) => (x === null || x === undefined ? null : Math.round(x * 10 ** d) / 10 ** d);
export const m8 = (avg) => Math.min(10, Math.max(1, 1 + (9 * (avg - 50)) / 50));

function lighthouse(runDir) {
  const file = path.join(runDir, 'lighthouse', 'index.json');
  if (!fs.existsSync(file)) return null;
  const rows = JSON.parse(fs.readFileSync(file, 'utf8'));
  const byPage = new Map();
  for (const r of rows) byPage.set(r.page, [...(byPage.get(r.page) ?? []), r]);
  const perPage = [...byPage].map(([page, rs]) => {
    // A run that produced no score counts as 0, so a page that cannot be measured is never left out.
    const perf = rs.map((r) => r.performance ?? 0);
    const a11y = rs.map((r) => r.accessibility ?? 0);
    const metrics = rs.map((r) => {
      try {
        const lhr = JSON.parse(fs.readFileSync(path.join(runDir, 'lighthouse', r.file), 'utf8'));
        const a = lhr.audits;
        return { fcp: a['first-contentful-paint']?.numericValue, lcp: a['largest-contentful-paint']?.numericValue, tbt: a['total-blocking-time']?.numericValue, cls: a['cumulative-layout-shift']?.numericValue, si: a['speed-index']?.numericValue };
      } catch { return {}; }
    });
    const med = (k) => median(metrics.map((m) => m[k]).filter((v) => typeof v === 'number'));
    return {
      page, runs: rs.length, errors: rs.filter((r) => r.error).map((r) => r.error),
      hostCpuBusyPct: median(rs.map((r) => r.hostCpuBusyPct).filter((v) => typeof v === 'number')),
      performance: median(perf), performanceRuns: perf, accessibility: median(a11y), accessibilityRuns: a11y,
      medianMetricsMs: { fcp: round(med('fcp'), 0), lcp: round(med('lcp'), 0), tbt: round(med('tbt'), 0), si: round(med('si'), 0), cls: round(med('cls'), 3) },
    };
  });
  // Opportunities and failing accessibility audits across all reports, for the next round.
  const opp = new Map();
  const a11yFail = new Map();
  for (const r of rows) {
    let lhr;
    try { lhr = JSON.parse(fs.readFileSync(path.join(runDir, 'lighthouse', r.file), 'utf8')); } catch { continue; }
    for (const ref of lhr.categories.performance?.auditRefs ?? []) {
      const a = lhr.audits[ref.id];
      if (!a || a.score === null || a.score >= 0.9 || a.scoreDisplayMode === 'informative' || a.scoreDisplayMode === 'notApplicable') continue;
      const e = opp.get(a.id) ?? { id: a.id, title: a.title, reports: 0, worstScore: 1, savingsMs: [] };
      e.reports++; e.worstScore = Math.min(e.worstScore, a.score);
      if (typeof a.metricSavings?.LCP === 'number') e.savingsMs.push(a.metricSavings.LCP);
      opp.set(a.id, e);
    }
    for (const ref of lhr.categories.accessibility?.auditRefs ?? []) {
      const a = lhr.audits[ref.id];
      if (!a || a.score === null || a.score >= 1 || a.scoreDisplayMode !== 'binary') continue;
      const e = a11yFail.get(a.id) ?? { id: a.id, title: a.title, pages: new Set() };
      e.pages.add(r.page);
      a11yFail.set(a.id, e);
    }
  }
  const cpu = rows.map((r) => r.hostCpuBusyPct).filter((v) => typeof v === 'number');
  return {
    perPage,
    hostCpuBusyPct: cpu.length ? { median: round(median(cpu)), min: round(Math.min(...cpu)), max: round(Math.max(...cpu)) } : null,
    performance: mean(perPage.map((p) => p.performance)),
    accessibility: mean(perPage.map((p) => p.accessibility)),
    opportunities: [...opp.values()].map((e) => ({ ...e, medianLcpSavingsMs: round(median(e.savingsMs), 0), savingsMs: undefined })).sort((a, b) => b.reports - a.reports || a.worstScore - b.worstScore),
    accessibilityFailures: [...a11yFail.values()].map((e) => ({ id: e.id, title: e.title, pages: [...e.pages] })),
  };
}

function axe(runDir) {
  const file = path.join(runDir, 'axe', 'axe-results.json');
  if (!fs.existsSync(file)) return null;
  const { results } = JSON.parse(fs.readFileSync(file, 'utf8'));
  const clean = results.filter((r) => r.reached && !r.error && r.violations.length === 0).length;
  const rules = new Map();
  for (const r of results) for (const v of r.violations) {
    const e = rules.get(v.id) ?? { id: v.id, impact: v.impact, help: v.help, pageStates: 0, nodes: 0 };
    e.pageStates++; e.nodes += v.nodes;
    rules.set(v.id, e);
  }
  return {
    pageStates: results.length, clean,
    score: results.length ? (clean === results.length ? 100 : (100 * clean) / results.length) : 0,
    unreached: results.filter((r) => !r.reached || r.error).map((r) => ({ page: r.page, viewport: r.viewport, state: r.state, error: r.error })),
    rules: [...rules.values()].sort((a, b) => b.pageStates - a.pageStates || b.nodes - a.nodes),
    failing: results.filter((r) => r.violations.length).map((r) => `${r.viewport} ${r.page} [${r.state}]: ${r.violations.map((v) => `${v.id}x${v.nodes}`).join(', ')}`),
  };
}

function suite(runDir) {
  const file = path.join(runDir, 'playwright', 'report.json');
  if (!fs.existsSync(file)) return null;
  const rep = JSON.parse(fs.readFileSync(file, 'utf8'));
  const tests = [];
  const walk = (s, trail) => {
    for (const spec of s.specs ?? []) for (const t of spec.tests ?? []) tests.push({ title: [...trail, spec.title].filter(Boolean).join(' > '), file: spec.file, project: t.projectName, status: t.status, results: (t.results ?? []).map((r) => r.status) });
    for (const c of s.suites ?? []) walk(c, [...trail, c.title]);
  };
  for (const s of rep.suites ?? []) walk(s, []);
  const passed = tests.filter((t) => t.status === 'expected').length;
  return {
    total: tests.length, passed,
    failed: tests.filter((t) => t.status === 'unexpected').length,
    flaky: tests.filter((t) => t.status === 'flaky').length,
    skipped: tests.filter((t) => t.status === 'skipped').length,
    score: tests.length ? (100 * passed) / tests.length : 0,
    stats: rep.stats,
    notPassed: tests.filter((t) => t.status !== 'expected').map((t) => `${t.status}: [${t.project}] ${t.file} > ${t.title} (${t.results.join(',') || 'not run'})`),
  };
}

export function score(runDir) {
  const lh = lighthouse(runDir);
  const ax = axe(runDir);
  const pw = suite(runDir);
  // A missing sub-measurement scores 0: M8 is never computed from part of the evidence.
  const sub = { lighthousePerformance: lh?.performance ?? 0, lighthouseAccessibility: lh?.accessibility ?? 0, axe: ax?.score ?? 0, suitePassRate: pw?.score ?? 0 };
  const avg = mean(Object.values(sub));
  const summary = {
    runDir, scoredAt: new Date().toISOString(),
    missing: [!lh && 'lighthouse', !ax && 'axe', !pw && 'suite'].filter(Boolean),
    subScores: Object.fromEntries(Object.entries(sub).map(([k, v]) => [k, round(v, 2)])),
    mean: round(avg, 2), m8: round(m8(avg), 2),
    lighthouse: lh, axe: ax, suite: pw,
  };
  fs.writeFileSync(path.join(runDir, 'summary.json'), JSON.stringify(summary, null, 2));
  return summary;
}

export function print(s) {
  const lines = [];
  lines.push(`M8 dashboard quality - ${s.runDir}`);
  if (s.missing.length) lines.push(`MISSING (scored 0): ${s.missing.join(', ')}`);
  if (s.lighthouse) {
    lines.push('', 'Lighthouse (mobile, median of runs)      perf  a11y   FCP ms   LCP ms   TBT ms   CLS    host CPU %');
    for (const p of s.lighthouse.perPage) lines.push(`  ${p.page.padEnd(38)} ${String(round(p.performance, 0)).padStart(4)}  ${String(round(p.accessibility, 0)).padStart(4)}  ${String(p.medianMetricsMs.fcp).padStart(7)}  ${String(p.medianMetricsMs.lcp).padStart(7)}  ${String(p.medianMetricsMs.tbt).padStart(7)}  ${String(p.medianMetricsMs.cls).padEnd(6)} ${p.hostCpuBusyPct === null ? 'n/a' : round(p.hostCpuBusyPct, 0)}${p.errors.length ? `  errors: ${p.errors.length}` : ''}`);
  }
  if (s.lighthouse?.hostCpuBusyPct) lines.push(`  host CPU busy during Lighthouse runs: median ${s.lighthouse.hostCpuBusyPct.median}%, range ${s.lighthouse.hostCpuBusyPct.min}-${s.lighthouse.hostCpuBusyPct.max}%`);
  if (s.axe) {
    lines.push('', `axe: ${s.axe.clean} of ${s.axe.pageStates} page-states clean`);
    for (const r of s.axe.rules) lines.push(`  ${r.id} (${r.impact}): ${r.pageStates} page-states, ${r.nodes} nodes`);
    for (const u of s.axe.unreached) lines.push(`  NOT REACHED: ${u.viewport} ${u.page} [${u.state}] ${u.error ?? ''}`);
  }
  if (s.suite) lines.push('', `Playwright: ${s.suite.passed} passed / ${s.suite.total} total (failed ${s.suite.failed}, flaky ${s.suite.flaky}, skipped ${s.suite.skipped})`);
  lines.push('', 'Sub-scores:');
  for (const [k, v] of Object.entries(s.subScores)) lines.push(`  ${k.padEnd(24)} ${v}`);
  lines.push(`  ${'mean'.padEnd(24)} ${s.mean}`, `  ${'M8'.padEnd(24)} ${s.m8}`);
  console.log(lines.join('\n'));
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const runDir = process.argv[2];
  if (!runDir) { console.error('usage: node score.mjs <runDir>'); process.exit(2); }
  print(score(path.resolve(runDir)));
}
