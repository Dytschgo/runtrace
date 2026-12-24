import { describe, expect, it } from 'vitest';
import { deviceName, hasConnected, readStatus } from './devices';

describe('connected computers', () => {
  it('reads the status and tolerates an older or silent service', () => {
    expect(readStatus(null)).toEqual({ canChange: false, hub: 'unknown', url: null, advice: '', serveCommand: '', devices: [] });
    const s = readStatus({ can_change: true, hub: { state: 'ready', url: 'https://hub.example:12443' }, devices: { mac: { last_contact_at: '2026-12-24T01:00:00Z', mcp: true }, pc: null } });
    expect(s.hub).toBe('ready');
    expect(s.devices).toEqual([{ name: 'mac', lastContactAt: '2026-12-24T01:00:00Z', mcp: true }, { name: 'pc', lastContactAt: null, mcp: false }]);
  });

  it('turns what a person types into a name the hub accepts', () => {
    expect(deviceName('Mac Mini')).toBe('mac-mini');
    expect(deviceName('--Büro PC!')).toBe('b-ro-pc-');
    expect(deviceName('x'.repeat(50))).toHaveLength(32);
  });

  it('waits for contact made after the code', () => {
    const at = (lastContactAt: string | null) => ({ name: 'mac', lastContactAt, mcp: false });
    expect(hasConnected(undefined, null)).toBe(false);
    expect(hasConnected(at(null), null)).toBe(false);
    expect(hasConnected(at('2026-12-24T01:00:00Z'), null)).toBe(true);
    expect(hasConnected(at('2026-12-24T01:00:00Z'), '2026-12-24T01:00:00Z')).toBe(false);
    expect(hasConnected(at('2026-12-24T01:00:05Z'), '2026-12-24T01:00:00Z')).toBe(true);
  });
});
