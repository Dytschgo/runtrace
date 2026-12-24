import { validDate } from './format';

export interface PeerSyncStatus {
  label: string;
  state: 'synced' | 'pulling' | 'incomplete' | 'unreachable' | 'unknown';
  records: number | null;
  lastSyncedAt: string | null;
  pages: number | null;
  changed: number | null;
  retrySeconds: number | null;
}

const object = (value: unknown): Record<string, unknown> => value !== null && typeof value === 'object' && !Array.isArray(value) ? value as Record<string, unknown> : {};
const count = (value: unknown) => typeof value === 'number' && Number.isSafeInteger(value) && value >= 0 ? value : null;
const timestamp = (value: unknown) => validDate(value)?.toISOString() ?? null;

/** Read only display fields. Peer URLs, errors and payloads never enter the view model. */
export function readPeers(value: unknown): PeerSyncStatus[] {
  return Object.entries(object(value)).map(([name, value], index) => {
    const peer = object(value);
    const state = peer.state;
    return {
      label: name.trim() && name.length <= 80 && !/[:/@\\\p{Cc}]/u.test(name) ? name : `Peer ${index + 1}`,
      state: state === 'synced' || state === 'pulling' || state === 'incomplete' || state === 'unreachable' ? state : 'unknown',
      records: count(peer.records),
      lastSyncedAt: timestamp(peer.last_synced_at) ?? (state === 'synced' ? timestamp(peer.at) : null),
      pages: count(peer.pages),
      changed: count(peer.changed),
      retrySeconds: count(peer.retry_seconds),
    };
  });
}

/** A computer whose background agent sends its history here. */
export interface ConnectedDevice { name: string; lastContactAt: string | null; mcp: boolean }

export function readDevices(value: unknown): ConnectedDevice[] {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return [];
  return Object.entries(value as Record<string, { last_contact_at?: unknown; mcp?: unknown } | null>).map(([name, d]) => ({
    name,
    lastContactAt: typeof d?.last_contact_at === 'string' ? d.last_contact_at : null,
    mcp: d?.mcp === true,
  }));
}
