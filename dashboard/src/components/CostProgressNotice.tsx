import { useEffect, useState } from 'react';
import { AlertTriangle, History, X } from 'lucide-react';
import { costNotice } from '../lib/costProgress';
import { useCostProgress, useMinute } from '../lib/data';
import { useSettings } from '../lib/settings';

/**
 * "Cost history: exact back to 12 Nov, filling in…" while the service reads the agents' logs for exact per-request
 * costs. It floats with the collection notice at the foot of the window, so it never moves the page, and it goes away
 * when the scan completes. A service without the progress route shows nothing.
 */
export function CostProgressNotice({ enabled }: { enabled: boolean }) {
  const { timezone } = useSettings();
  const now = useMinute();
  const { progress, lastMoved } = useCostProgress(enabled);
  // Polling is every 15 s; the stall clock reads the real time so it does not wait for the next minute.
  const notice = enabled ? costNotice(progress, timezone, Math.max(now, Date.now()), lastMoved) : null;
  // Hidden for this kind until it changes, so a stall or a failure is still shown after a running scan was hidden.
  const [hidden, setHidden] = useState<string | null>(() => { try { return sessionStorage.getItem('runtrace.costNoticeHidden'); } catch { return null; } });
  useEffect(() => { try { if (hidden) sessionStorage.setItem('runtrace.costNoticeHidden', hidden); } catch { /* only a convenience */ } }, [hidden]);
  if (!notice || hidden === notice.kind) return null;
  const Icon = notice.tone === 'warning' ? AlertTriangle : History;
  return (
    <div className="collector-notice cost-notice" role="status" data-kind={notice.kind}>
      <Icon size={14} aria-hidden="true" className="cost-notice-icon" />
      <strong>{notice.title}</strong>
      <span className="cost-notice-facts">{notice.facts.join(' · ')}</span>
      <span className="cost-notice-detail">{notice.detail}</span>
      <button type="button" className="icon-btn collector-close" aria-label="Hide the cost history notice" title="Hide this notice" onClick={() => setHidden(notice.kind)}><X size={14} aria-hidden="true" /></button>
    </div>
  );
}
