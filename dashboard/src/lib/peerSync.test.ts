import { describe, expect, it } from 'vitest';
import { readDevices } from './peerSync';

describe('connected computers', () => {
  it('reads each computer and tolerates an older or silent service', () => {
    expect(readDevices(undefined)).toEqual([]);
    expect(readDevices([])).toEqual([]);
    expect(readDevices({ mac: { last_contact_at: '2026-12-24T01:00:00Z', mcp: true }, pc: { last_contact_at: null, mcp: false }, odd: null })).toEqual([
      { name: 'mac', lastContactAt: '2026-12-24T01:00:00Z', mcp: true },
      { name: 'pc', lastContactAt: null, mcp: false },
      { name: 'odd', lastContactAt: null, mcp: false },
    ]);
  });
});
