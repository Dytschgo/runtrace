import { leftOf, quotaPace } from '../../../dashboard/src/lib/quota.ts';

// Extend the dashboard pace from the last known sample, as in backtest-quota.mjs.
export function forecast({ minutes, resetAt }, readings, now, target) {
  const pace = quotaPace(readings, minutes, resetAt, now);
  if (!pace) return null;

  const used = readings.reduce((peak, reading) => Math.max(peak, reading.used), -Infinity);
  const hours = (target - readings.at(-1).at) / 3_600_000;
  return 100 - leftOf(used + pace.perHour * hours);
}
