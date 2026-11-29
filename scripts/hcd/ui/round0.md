# M8 round 0 baseline (0c5b132)

Measured on 2026-11-29 by `scripts/hcd/ui/run.ps1` against the release binary built from 0c5b132 over the synthetic
fixture. Raw output: `D:\Scratch\Runtrace\hcd-ui\runs\20261129T132038Z\` (`summary.json` holds everything below).
The host was shared with other agents: whole-host CPU was busy for a median of 91.6 % (63–100 %) during the
Lighthouse runs, so performance scores are likely lower than on an idle machine.

| Sub-score | Value |
| --- | --- |
| Lighthouse performance (mobile, mean of page medians) | 60.77 |
| Lighthouse accessibility (mobile) | 99.77 |
| Axe (59 of 61 page-states clean) | 96.72 |
| Playwright suite (189 of 189 passed, no retries) | 100 |
| **Mean** | **89.31** |
| **M8** | **8.08** |

| Page | Perf runs | Perf median | A11y median | LCP ms | TBT ms | CLS |
| --- | --- | --- | --- | --- | --- | --- |
| Overview | 60/57/55 | 57 | 100 | 5284 | 405 | 0.209 |
| Activity | 57/57/55 | 57 | 100 | 7383 | 328 | 0.217 |
| Models | 59/43/60 | 59 | 100 | 9869 | 259 | 0.224 |
| Harnesses | 49/50/45 | 49 | 100 | 16024 | 418 | 0.294 |
| Projects | 60/60/63 | 60 | 97 | 7278 | 174 | 0.269 |
| Threads | 55/46/48 | 48 | 100 | 8363 | 588 | 0.244 |
| Agent Trees | 66/69/69 | 69 | 100 | 5248 | 238 | 0.165 |
| Tool Calls | 62/56/54 | 56 | 100 | 13645 | 289 | 0.226 |
| Quota and Resets | 75/75/75 | 75 | 100 | 5014 | 111 | 0.141 |
| Storage | 70/70/70 | 70 | 100 | 4870 | 118 | 0.219 |
| Data Quality | 51/51/57 | 51 | 100 | 14820 | 153 | 0.599 |
| Settings | 75/77/73 | 75 | 100 | 4768 | 151 | 0.131 |
| Search | 62/64/66 | 64 | 100 | 7313 | 182 | 0.224 |

## Biggest problems for the next round

1. **Largest Contentful Paint** of 4.8–16 s under mobile throttling on every page; worst are Harnesses, Data Quality
   and Tool Calls. Lighthouse estimates the largest savings from unused JavaScript (about 1.2 s LCP, in all 39 reports),
   render-blocking requests (about 0.6 s) and unused CSS (about 0.3 s).
2. **Cumulative Layout Shift** of 0.13–0.60 on every page (good is ≤ 0.1); Data Quality is worst at 0.60. Every
   report flags layout-shift culprits.
3. **Total Blocking Time** up to 588 ms (Threads) and 405–418 ms (Overview, Harnesses); forced reflows are flagged in
   37 of 39 reports.
4. **Axe `label-content-name-mismatch`** (serious, WCAG 2.5.3) on Overview with a hint open, at both widths: the hint
   control `span[aria-label="Turns left out"]` has an accessible name that does not contain its visible text.
5. **Lighthouse `target-size`** on Projects (accessibility 97): touch targets too small or too close.
