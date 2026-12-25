/** A computer whose background agent sends its history here. */
export interface Device { name: string; lastContactAt: string | null; mcp: boolean }

export type HubState = 'missing' | 'signed_out' | 'not_serving' | 'public' | 'ready' | 'unknown';

export interface DevicesStatus {
  /** Only the dashboard opened on the hub itself may add or change computers. */
  canChange: boolean;
  hub: HubState;
  url: string | null;
  advice: string;
  serveCommand: string;
  devices: Device[];
}

/** What to paste on the other computer. */
export interface Connection { name: string; unix: string; windows: string }

export type DeviceSystem = 'unix' | 'windows';

const HUB: HubState[] = ['missing', 'signed_out', 'not_serving', 'public', 'ready'];
const text = (v: unknown) => (typeof v === 'string' ? v : '');

export function readStatus(value: unknown): DevicesStatus {
  const v = (value && typeof value === 'object' ? value : {}) as Record<string, unknown>;
  const hub = (v.hub && typeof v.hub === 'object' ? v.hub : {}) as Record<string, unknown>;
  const devices = (v.devices && typeof v.devices === 'object' && !Array.isArray(v.devices) ? v.devices : {}) as Record<string, { last_contact_at?: unknown; mcp?: unknown } | null>;
  return {
    canChange: v.can_change === true,
    hub: HUB.find((s) => s === hub.state) ?? 'unknown',
    url: text(hub.url) || null,
    advice: text(v.advice),
    serveCommand: text(v.serve_command),
    devices: Object.entries(devices).map(([name, d]) => ({ name, lastContactAt: text(d?.last_contact_at) || null, mcp: d?.mcp === true })),
  };
}

/** A name as the hub accepts it, from what a person types: "Mac Mini" becomes mac-mini. */
export function deviceName(typed: string): string {
  return typed.toLowerCase().replace(/[^a-z0-9]+/g, '-').replace(/^-+/, '').slice(0, 32);
}

/** It counts as connected once it spoke to the hub after its code was made. */
export function hasConnected(device: Device | undefined, since: string | null): boolean {
  return !!device?.lastContactAt && Date.parse(device.lastContactAt) > Date.parse(since ?? '1970-01-01T00:00:00Z');
}

const HEADERS = { 'x-runtrace-action': 'device', Accept: 'application/json' };

export async function fetchDevices(signal?: AbortSignal): Promise<DevicesStatus> {
  const res = await fetch('/api/v1/devices', { signal, headers: HEADERS });
  if (!res.ok) throw new Error(`HTTP ${res.status}`);
  return readStatus(await res.json());
}

export async function changeDevice<T>(action: 'add' | 'renew' | 'remove' | 'mcp', name: string, allowMcp = false): Promise<T> {
  let res: Response;
  try {
    res = await fetch('/api/v1/devices', { method: 'POST', headers: { ...HEADERS, 'content-type': 'application/json' }, body: JSON.stringify({ action, name, allow_mcp: allowMcp }) });
  } catch {
    throw new Error('Runtrace could not be reached.');
  }
  const body = (await res.json().catch(() => null)) as { error?: { message?: string } } | null;
  if (!res.ok) throw new Error(body?.error?.message ?? `The service answered ${res.status}.`);
  return body as T;
}
