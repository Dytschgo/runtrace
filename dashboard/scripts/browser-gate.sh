#!/usr/bin/env bash
# Run from dashboard/ with the release executable built after dashboard/dist.
set -euo pipefail
if [[ -n ${RUNTRACE_BASE_URL:-} ]]; then
  echo 'Browser checks require the isolated fixture.' >&2
  exit 1
fi
case "${1:-}" in
  smoke) args=(--project=journeys release-smoke.spec.ts investigation.spec.ts ux-review.spec.ts) ;;
  full) args=() ;;
  *) echo 'Use smoke or full' >&2; exit 2 ;;
esac
report=$(mktemp)
trap 'rm -f "$report"' EXIT
PLAYWRIGHT_JSON_OUTPUT_FILE="$report" npm run test:e2e -- --workers="${RUNTRACE_BROWSER_WORKERS:-2}" --forbid-only --reporter=list,json "${args[@]}"
node --input-type=module - "$report" <<'JS'
import { readFileSync } from 'node:fs';
const { stats } = JSON.parse(readFileSync(process.argv[2], 'utf8'));
console.log(stats);
if (!stats.expected || stats.skipped || stats.flaky || stats.unexpected) process.exit(1);
JS
