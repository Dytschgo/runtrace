import { useId } from 'react';
import { CheckCircle2, Loader, TriangleAlert, XCircle } from 'lucide-react';
import { fmtDateTime, fmtInt } from '../lib/format';
import type { ConnectedDevice, PeerSyncStatus } from '../lib/peerSync';
import { useUrl } from '../lib/url';
import { AppLink, Panel, Unknown } from './ui';

function PeerTime({ value, timezone }: { value: string | null; timezone: string }) {
  return value ? <time dateTime={value}>{fmtDateTime(value, timezone)}</time> : <Unknown label="Unknown" />;
}

const STATUS = {
  synced: { label: 'Synced', tone: 'good', Icon: CheckCircle2 },
  pulling: { label: 'Pulling', tone: 'accent', Icon: Loader },
  incomplete: { label: 'Incomplete', tone: 'warn', Icon: TriangleAlert },
  unreachable: { label: 'Unreachable', tone: 'crit', Icon: XCircle },
  unknown: { label: 'Unknown', tone: 'unknown', Icon: TriangleAlert },
};

export function PeerSyncPanel({ peers, timezone, stale = false }: { peers: PeerSyncStatus[]; timezone: string; stale?: boolean }) {
  const id = useId();
  if (!peers.length) return null;
  return (
    <Panel title="Peer sync" sub="Other collectors configured for this installation">
      <section aria-label="Configured peer sync status">
        {stale && <p className="fine" role="status">Peer status could not be refreshed. Showing the last reported status.</p>}
        <div className="instance-grid">
          {peers.map((peer, index) => {
            const { label, tone, Icon } = STATUS[peer.state];
            const heading = `${id}-${index}`;
            return (
              <article className="instance" aria-labelledby={heading} key={index}>
                <h3 id={heading}>{peer.label}</h3>
                <dl className="facts">
                  <div><dt>Status</dt><dd>{peer.state === 'unknown' ? <Unknown label="Unknown" /> : <span className={`status status-${tone}`}><Icon size={13} aria-hidden="true" />{label}</span>}</dd></div>
                  {peer.state === 'synced' && <div><dt>Records on this hub</dt><dd>{peer.records === null ? <Unknown label="Unknown" /> : fmtInt(peer.records)}</dd></div>}
                  {(peer.state === 'pulling' || peer.state === 'incomplete') && <>
                    <div><dt>Pages read</dt><dd>{peer.pages === null ? <Unknown label="Unknown" /> : fmtInt(peer.pages)}</dd></div>
                    <div><dt>Records written</dt><dd>{peer.changed === null ? <Unknown label="Unknown" /> : fmtInt(peer.changed)}</dd></div>
                  </>}
                  {peer.state === 'unreachable' && <div><dt>Reported retry delay</dt><dd>{peer.retrySeconds === null ? <Unknown label="Unknown" /> : `${fmtInt(peer.retrySeconds)} seconds`}</dd></div>}
                  <div><dt>Last successful sync</dt><dd><PeerTime value={peer.lastSyncedAt} timezone={timezone} /></dd></div>
                </dl>
                {peer.state === 'pulling' && <p className="fine instance-caps">The total number of pages is unknown.</p>}
                {peer.state === 'incomplete' && <p className="fine instance-caps">Record counts differ. Run <code>runtrace sync status</code> on the hub to see which record types differ.</p>}
                {peer.state === 'unreachable' && <p className="fine instance-caps">Runtrace will retry automatically. Check that the peer is online and sharing.</p>}
                {peer.state === 'unknown' && <p className="fine instance-caps">Waiting for a status report from the hub.</p>}
              </article>
            );
          })}
        </div>
      </section>
    </Panel>
  );
}

/** Computers that push to this hub. A quiet one may only be asleep, so its age is shown and not judged. */
export function DevicesPanel({ devices, timezone }: { devices: ConnectedDevice[]; timezone: string }) {
  if (!devices.length) return null;
  return (
    <Panel title="Connected computers" sub="Their background agent sends history here">
      <dl className="facts">
        {devices.map((d) => (
          <div key={d.name}>
            <dt>{d.name}</dt>
            <dd>{d.lastContactAt ? <>Last contact <PeerTime value={d.lastContactAt} timezone={timezone} /></> : 'No contact since Runtrace started'}{d.mcp && ' · may query over MCP'}</dd>
          </div>
        ))}
      </dl>
    </Panel>
  );
}

/** Independent of the local collector notice: a peer problem must never replace a local issue. */
export function PeerSyncNotice({ peers, stale = false }: { peers: PeerSyncStatus[]; stale?: boolean }) {
  const { hrefPage } = useUrl();
  const affected = peers.filter((peer) => peer.state === 'unreachable' || peer.state === 'incomplete');
  if (!affected.length) return null;
  return (
    <div className="collector-notice" role="status" aria-label="Peer sync needs attention">
      <strong>Peer sync needs attention.</strong>
      <span>{fmtInt(affected.length)} {affected.length === 1 ? 'peer is' : 'peers are'} unreachable or incomplete.</span>
      {stale && <span>The last refresh failed.</span>}
      <AppLink href={hrefPage('Settings')}>Review peer sync in Settings</AppLink>
    </div>
  );
}
