import { describe, expect, it } from 'vitest';
import { fireEvent, render, screen } from '@testing-library/react';
import { AGENTS, INSTRUCTIONS, IntegrationsPanel } from './Integrations';
import { readReport } from './QuotaNotifications';

describe('agent integrations', () => {
  it('carries every supported agent with its checked-in snippet', () => {
    expect(AGENTS.map((a) => a.key)).toEqual(['claude', 'codex', 'gemini', 'antigravity', 'grok', 'muse']);
    for (const a of AGENTS) expect(a.snippet).toMatch(/runtrace/);
    expect(AGENTS.find((a) => a.key === 'codex')!.snippet).toContain('[mcp_servers.runtrace]');
    expect(INSTRUCTIONS).toContain('can_i_spend');
  });

  it('shows the preview and apply commands for the chosen agent, never anything that runs them', () => {
    render(<IntegrationsPanel />);
    expect(screen.getByRole('button', { name: 'Copy runtrace integrations install --agent claude --dry-run' })).toBeInTheDocument();
    fireEvent.change(screen.getByRole('combobox', { name: 'Agent' }), { target: { value: 'grok' } });
    expect(screen.getByRole('button', { name: 'Copy runtrace integrations install --agent grok --apply' })).toBeInTheDocument();
    expect(screen.getByRole('region', { name: 'Grok Build MCP registration' })).toHaveTextContent('[mcp_servers.runtrace]');
    // Grok has no prompt hook; only Claude Code and Codex do.
    expect(screen.queryByText('Optional: check every prompt with a hook')).toBeNull();
  });
});

describe('quota notification settings', () => {
  it('reads an answer defensively', () => {
    expect(readReport({ notifications: false, early_notice_used_pct: 85, muted_providers: ['claude', 3], source: 'saved', snoozed: [{ provider: 'codex', snoozed_until: '2026-11-08T14:07:00Z' }, { provider: 1 }] })).toEqual({
      notifications: false, early_notice_used_pct: 85, muted_providers: ['claude'], source: 'saved', snooze_minutes: 30, snoozed: [{ provider: 'codex', snoozed_until: '2026-11-08T14:07:00Z' }],
    });
    expect(readReport({ early_notice_used_pct: 120 })).toMatchObject({ notifications: true, early_notice_used_pct: null, source: 'config' });
  });
});
