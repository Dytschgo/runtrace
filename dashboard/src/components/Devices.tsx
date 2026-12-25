import { useEffect, useRef, useState } from 'react';
import { useQuery } from '@tanstack/react-query';
import { CheckCircle2, Loader, Plus, TriangleAlert } from 'lucide-react';
import { changeDevice, deviceName, fetchDevices, hasConnected, type Connection, type Device, type DevicesStatus, type DeviceSystem } from '../lib/devices';
import { fmtDateTime, fmtRelative } from '../lib/format';
import { useMinute } from '../lib/data';
import { CopyBlock } from './Integrations';
import { Async, Command, Panel, Segmented, SkeletonRows } from './ui';

/** The code that is on screen, and the last contact its computer had before it: a later one means the code was used. */
interface Pending { connection: Connection; before: string | null }

/**
 * Settings › Connected computers. Adding one is a name and one command to paste there; the page then waits for that
 * computer to call. Codes are made only for the dashboard opened on the hub itself, because the dashboard has no login.
 */
export function DevicesPanel({ timezone }: { timezone: string }) {
  const [adding, setAdding] = useState(false);
  const [pending, setPending] = useState<Pending | null>(null);
  const status = useQuery({ queryKey: ['devices'], retry: false, refetchInterval: pending ? 3_000 : 15_000, queryFn: ({ signal }) => fetchDevices(signal) });
  const add = useRef<HTMLButtonElement>(null);
  const close = () => { setAdding(false); setPending(null); add.current?.focus(); };
  const reload = () => { void status.refetch(); };
  const open = adding || pending !== null;
  return (
    <Panel
      title="Connected computers" sub="Their background agent sends history here"
      action={status.data?.canChange && <button ref={add} type="button" className="btn" aria-expanded={open} onClick={() => (open ? close() : setAdding(true))}>{!open && <Plus size={14} aria-hidden="true" />}{open ? 'Close' : 'Add a computer'}</button>}
    >
      <Async query={status} skeleton={<SkeletonRows rows={2} label="Loading connected computers" />} compact>
        {(s) => (
          <div className="devices">
            {!s.canChange && <p className="fine">To add or change computers, open the dashboard on the hub itself.</p>}
            {open && (pending
              ? <Waiting pending={pending} device={s.devices.find((d) => d.name === pending.connection.name)} timezone={timezone} onDone={close} />
              : <AddForm s={s} onRecheck={reload} checking={status.isFetching} onMade={(connection) => { setPending({ connection, before: s.devices.find((d) => d.name === connection.name)?.lastContactAt ?? null }); reload(); }} />)}
            <DeviceList s={s} timezone={timezone} onChanged={reload} onRenewed={(connection, before) => setPending({ connection, before })} />
          </div>
        )}
      </Async>
    </Panel>
  );
}

function AddForm({ s, checking, onRecheck, onMade }: { s: DevicesStatus; checking: boolean; onRecheck: () => void; onMade: (c: Connection) => void }) {
  const [typed, setTyped] = useState('');
  const [mcp, setMcp] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const input = useRef<HTMLInputElement>(null);
  const ready = s.hub === 'ready';
  useEffect(() => { if (ready) input.current?.focus(); }, [ready]);

  if (!ready) return (
    <section className="device-step" aria-labelledby="dev-hub">
      <h3 id="dev-hub"><TriangleAlert size={14} aria-hidden="true" /> First, make this hub reachable</h3>
      {s.hub === 'not_serving' ? <>
        <p className="fine">Tailscale is running. Give the hub its private address with this command, in a terminal on this computer:</p>
        <Command text={s.serveCommand} />
      </> : <p className="fine">{s.advice}</p>}
      {s.hub === 'missing' && <p className="fine">Install it on this computer and on the ones you want to connect, and sign in to the same account everywhere.</p>}
      <button type="button" className="btn" onClick={onRecheck} disabled={checking}>{checking ? 'Checking…' : 'Check again'}</button>
    </section>
  );

  const name = deviceName(typed).replace(/-+$/, '');
  const submit = async () => {
    setBusy(true);
    setError('');
    try {
      onMade(await changeDevice<Connection>('add', name, mcp));
    } catch (e) {
      setError((e as Error).message);
      setBusy(false);
    }
  };
  return (
    <form className="device-step form" onSubmit={(e) => { e.preventDefault(); if (name && !busy) void submit(); }}>
      <p className="fine"><CheckCircle2 size={13} className="device-ok" aria-hidden="true" /> This hub is reachable at <span className="mono">{s.url}</span></p>
      <label className="field">
        <span className="field-label">Name of the other computer</span>
        <input ref={input} value={typed} onChange={(e) => setTyped(e.target.value)} placeholder="mac-mini" autoComplete="off" spellCheck={false} aria-describedby="dev-name" />
      </label>
      <p id="dev-name" className="fine">{name && name !== typed ? <>Shown in the dashboard as <b>{name}</b>.</> : 'Shown in the dashboard as the machine.'}</p>
      <label className="device-check"><input type="checkbox" checked={mcp} onChange={(e) => setMcp(e.target.checked)} /> Let agents on that computer query this hub (MCP)</label>
      {error && <p className="device-error" role="alert">{error}</p>}
      <button type="submit" className="btn" disabled={!name || busy}>{busy ? 'Creating…' : 'Create the command'}</button>
    </form>
  );
}

function Waiting({ pending, device, timezone, onDone }: { pending: Pending; device: Device | undefined; timezone: string; onDone: () => void }) {
  const [system, setSystem] = useState<DeviceSystem>('unix');
  const { connection } = pending;
  const connected = hasConnected(device, pending.before);
  const heading = useRef<HTMLHeadingElement>(null);
  useEffect(() => { heading.current?.focus(); }, []);
  return (
    <section className="device-step" aria-labelledby="dev-run">
      <h3 id="dev-run" ref={heading} tabIndex={-1}>Run this on {connection.name}</h3>
      <Segmented label="Its system" value={system} onChange={setSystem} options={[{ value: 'unix', label: 'macOS or Linux' }, { value: 'windows', label: 'Windows' }]} />
      <p className="fine">Tailscale must be connected there too, with the same account. Paste this into {system === 'windows' ? 'PowerShell' : 'a terminal'}:</p>
      <CopyBlock text={connection[system]} label={`command for ${connection.name}`} />
      <p className="fine">It contains a code that works like a password for this one computer. It is shown only now.</p>
      <p role="status" className="device-wait">
        {connected && device?.lastContactAt
          ? <><CheckCircle2 size={15} className="device-ok" aria-hidden="true" /> <span><b>{connection.name} is connected</b> since {fmtDateTime(device.lastContactAt, timezone)}. Its history appears as it is read.</span></>
          : <><Loader size={15} className="device-spin" aria-hidden="true" /> Waiting for {connection.name}…</>}
      </p>
      <button type="button" className="btn" onClick={onDone}>{connected ? 'Done' : 'Close'}</button>
    </section>
  );
}

function DeviceList({ s, timezone, onChanged, onRenewed }: { s: DevicesStatus; timezone: string; onChanged: () => void; onRenewed: (c: Connection, before: string | null) => void }) {
  const now = useMinute();
  const [error, setError] = useState('');
  const [removing, setRemoving] = useState<string | null>(null);
  const act = async (run: () => Promise<unknown>) => {
    setError('');
    try { await run(); } catch (e) { setError((e as Error).message); }
    setRemoving(null);
    onChanged();
  };
  if (!s.devices.length) return <p className="fine">No other computer sends its history here yet.</p>;
  return (
    <>
      {error && <p className="device-error" role="alert">{error}</p>}
      <ul className="device-list">
        {s.devices.map((d) => (
          <li key={d.name}>
            <span className="device-name"><b>{d.name}</b>
              <small className="fine">{d.lastContactAt ? <>Last contact <time dateTime={d.lastContactAt} title={fmtDateTime(d.lastContactAt, timezone)}>{fmtRelative(d.lastContactAt, now)}</time></> : 'No contact since Runtrace started'}{!s.canChange && d.mcp && ' · may query over MCP'}</small>
            </span>
            {s.canChange && (removing === d.name ? (
              <span className="device-actions" role="group" aria-label={`Remove ${d.name}?`}>
                <small className="fine">Its history stays here.</small>
                <button type="button" className="btn" autoFocus onClick={() => act(() => changeDevice('remove', d.name))}>Remove {d.name}</button>
                <button type="button" className="btn btn-quiet" onClick={() => setRemoving(null)}>Keep</button>
              </span>
            ) : (
              <span className="device-actions">
                <label className="device-check"><input type="checkbox" checked={d.mcp} onChange={(e) => { const on = e.target.checked; void act(() => changeDevice('mcp', d.name, on)); }} aria-label={`Let agents on ${d.name} query this hub over MCP`} /> MCP</label>
                <button type="button" className="btn btn-quiet" title="The old code stops working at once" aria-label={`New code for ${d.name}`} onClick={() => act(async () => onRenewed(await changeDevice<Connection>('renew', d.name), d.lastContactAt))}>New code</button>
                <button type="button" className="btn btn-quiet" aria-label={`Remove ${d.name}`} onClick={() => setRemoving(d.name)}>Remove</button>
              </span>
            ))}
          </li>
        ))}
      </ul>
    </>
  );
}
