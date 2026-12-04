# M8 round 2 (task hcd-ui2)

Measured on 2026-11-29 by `pwsh scripts/hcd/ui/run.ps1 -Task hcd-ui2 -Port 4443 -SuitePort 4444 -ChromePorts 4445-4449`
against the release binary built from this branch (embedded dashboard) over the synthetic fixture. Raw output:
`D:\Scratch\Runtrace\hcd-ui2\runs\20261129T151540Z\`. Whole-host CPU was busy for a median of 34.9 % (11–76 %) during
the Lighthouse runs (shared machine). The navigation now has 14 pages (Cost was added), all measured.

| Sub-score | Round 0 | Round 2 |
| --- | --- | --- |
| Lighthouse performance (mobile, mean of page medians) | 60.77 | 91.5 |
| Lighthouse accessibility (mobile) | 99.77 | 100 |
| Axe (clean page-states) | 96.72 (59/61) | 100 (65/65) |
| Playwright suite (no retries) | 100 (189/189) | 100 (196/196) |
| **Mean** | 89.31 | **97.88** |
| **M8** | 8.08 | **9.62** |

| Page | Perf median | LCP ms | TBT ms | CLS |
| --- | --- | --- | --- | --- |
| Overview | 81 | 3455 | 427 | 0.004 |
| Activity | 95 | 2767 | 98 | 0 |
| Models | 92 | 3335 | 98 | 0 |
| Harnesses | 82 | 4202 | 202 | 0 |
| Projects | 94 | 3034 | 90 | 0.018 |
| Cost | 91 | 3362 | 121 | 0 |
| Threads | 85 | 3061 | 361 | 0.007 |
| Agent Trees | 90 | 3360 | 156 | 0 |
| Tool Calls | 93 | 2957 | 96 | 0 |
| Quota and Resets | 96 | 2696 | 80 | 0 |
| Storage | 97 | 2520 | 69 | 0 |
| Data Quality | 93 | 3165 | 69 | 0.01 |
| Settings | 96 | 2712 | 71 | 0 |
| Search | 96 | 2713 | 89 | 0 |

## What moved it

1. Compression: dashboard files precompressed at build (brotli/gzip), API answers compressed by the service. The full
   turn history went from 2.35 MB to 227 KB on the wire.
2. Early data: an inline script in index.html asks for the opened page's light first reads and preloads its chunk
   while the app downloads. Large lists are deliberately left to the page (read early they delay the app's code).
3. Layout held while loading (time slider, stat notes, late panels, floating collector notice): CLS 0.13–0.60 → ≤ 0.02.
4. Daily bars drawn as SVG instead of Recharts (one chart cost ~250 ms of 4×-throttled main thread).
5. No forced layouts after renders (Overview list fade, nav ink, trace width); a race that read the turn history twice;
   per-quarter-hour caching of timezone lookups.

## Still below 90

Overview (81), Harnesses (82) and Threads (85). Their headline or tokens need the whole 2,000-turn history
(2.35 MB of JSON): its download shares the simulated slow-4G line before the largest paint, and parsing and summing it
is most of their remaining TBT. A smaller lean turn shape from the service, or server-side per-harness and per-thread
token totals, would be the next step.
