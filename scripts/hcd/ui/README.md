# M8 dashboard quality harness

Measures metric **M8** from `docs/history/hill-climb-delusional.md`: the mean of four sub-scores, each 0–100, mapped linearly
onto 1–10 with **M8 = clamp(1 + 9 × (mean − 50) / 50, 1, 10)** (mean ≤ 50 → 1, mean 100 → 10).

## What is measured

Everything runs against the real `runtrace serve` release binary with its embedded dashboard, over the synthetic
fixture that `runtrace fixture --now 2026-11-08T13:37:00.000Z` builds (`crates/core/src/fixture.rs`), the same store and
service configuration the browser suite uses (`dashboard/tests/global-setup.ts`). The harness refuses to run if the
binary embeds a different dashboard than `dashboard/dist`. It never reads a real database or T3 source.

**Pages.** The navigation pages in `PAGES` (`dashboard/src/lib/url.ts`, read at run time) plus Search: 13 today.
Each page is opened at `/?page=<name>&range=all` (Search adds `q=the`). `range=all` makes the view independent of the
browser clock, which Lighthouse cannot pin.

1. **Lighthouse performance (mobile).** Lighthouse 13.6.0, default configuration (mobile form factor and screen
   emulation, simulated throttling: slow 4G, 4× CPU slowdown), category `performance`, in headless Playwright Chromium
   (one browser, a new tab and cleared origin storage per run; see Running it). Each page is measured 3 times; the page value is the **median** of its 3 scores (×100). A run that
   errors or yields no score counts as 0. Sub-score = mean of the page medians.
2. **Lighthouse accessibility (mobile).** Same runs, category `accessibility`, same median and mean.
3. **Axe.** axe-core 4.14 through `@axe-core/playwright` with tags `wcag2a, wcag2aa, wcag21a, wcag21aa, best-practice`,
   browser clock pinned to the fixture instant, at **desktop 1280×900** and **phone 390×844**. Page-states per width:
   - `loaded`: every page after its heading appears and the network is idle;
   - `disclosures-open`: every page that has visible closed `button[aria-expanded="false"]` controls (fold buttons,
     the phone filter panel, the exact-dates panel), all opened; pages without any are not counted for this state;
   - `shortcuts-dialog` and `hint-open` on Overview, `tool-call-dialog` on Tool Calls, `thread-detail` and
     `thread-story` on Threads, `tree-node-selected` on Agent Trees (the interactive states the suite reaches).

   A required state that cannot be reached counts as a failed page-state and is listed as NOT REACHED.
   **Sub-score = 100 if every page-state has zero violations, otherwise 100 × clean page-states / page-states.**
   Every violated rule id is recorded with its page-state and node counts.
4. **Browser suite pass rate.** The full existing Playwright suite in `dashboard/tests` (both projects, `journeys` and
   `frame-rate`), run with `--retries=0` on its own fixture service. **Sub-score = 100 × passed / total**, where passed
   means status `expected`; failed, flaky and skipped tests (including tests not run because a dependency project
   failed) count as not passed.

A missing sub-measurement scores 0, so M8 is never computed from partial evidence.

## Running it

Build once per change, in PowerShell, from the repository root:

```powershell
. scripts/scratch-env.ps1 -Task hcd-ui
Push-Location dashboard; npm ci; npm run build; Pop-Location
cargo build --release --locked
```

Then measure and score (installs the harness's pinned packages and Playwright Chromium on first use):

```powershell
pwsh scripts/hcd/ui/run.ps1                 # all four sub-measurements, then the score
pwsh scripts/hcd/ui/run.ps1 -Only axe       # lighthouse, axe, suite; comma-separated
node scripts/hcd/ui/score.mjs <runDir>      # re-score a finished run
```

Ports: fixture service 4440, the suite's own service 4441, Lighthouse's Chrome debugging port the first bindable one
in 4442–4449 (task `hcd-ui`). One headless Chrome serves all Lighthouse runs; Lighthouse opens a new tab and clears the
origin's cache and storage before each run. (A fresh Chrome per run is not used: on this Windows host a killed Chrome
holds its debugging port for minutes, which exhausts the port range.) Each run records the whole-host CPU busy share
while it ran (`hostCpuBusyPct`), because simulated throttling still depends on the real CPU and the machine is shared.
Raw output goes to `D:\Scratch\Runtrace\hcd-ui\runs\<UTC timestamp>\`:

| Path | Content |
| --- | --- |
| `lighthouse/<page>-run<n>.json`, `lighthouse/index.json` | every Lighthouse report; per-run scores and host CPU load |
| `axe/axe-results.json` | every page-state with its violations (rule, impact, node count, first targets) |
| `playwright/report.json`, `playwright/suite.log`, `playwright/test-results/` | the suite's JSON report, log and artifacts |
| `summary.json` | sub-scores, mean, M8, per-page medians, Lighthouse opportunities, axe rules, tests not passed |

Lighthouse is run first, alone, because its scores are sensitive to other load on the machine; the suite runs last.
Performance scores still vary between machines and runs; compare rounds on the same machine.
