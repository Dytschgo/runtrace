import { useRef, useState } from 'react';
import { Check, Copy } from 'lucide-react';
import claudeHooks from '../../../integrations/claude.hooks.json?raw';
import claudeMcp from '../../../integrations/claude.mcp.json?raw';
import codexHooks from '../../../integrations/codex.hooks.json?raw';
import codexMcp from '../../../integrations/codex.mcp.toml?raw';
import googleMcp from '../../../integrations/google.mcp.json?raw';
import grokMcp from '../../../integrations/grok.mcp.toml?raw';
import museMcp from '../../../integrations/muse.mcp.json?raw';
import instructions from '../../../integrations/agent-instructions.md?raw';
import { Command, Panel, SelectField } from './ui';

/** One agent CLI Runtrace can register with: where its settings live, the snippet, and where the rules go. */
export interface AgentIntegration {
  key: 'claude' | 'codex' | 'gemini' | 'antigravity' | 'grok' | 'muse';
  name: string;
  settings: string;
  format: 'JSON' | 'TOML';
  snippet: string;
  rules: string;
  hook?: { file: string; snippet: string };
}

/** The snippets are the checked-in files in integrations/, read at build time, so the page and the repository agree. */
export const AGENTS: AgentIntegration[] = [
  { key: 'claude', name: 'Claude Code', settings: '~/.claude.json (or .mcp.json at a project root)', format: 'JSON', snippet: claudeMcp, rules: 'CLAUDE.md', hook: { file: '.claude/settings.local.json', snippet: claudeHooks } },
  { key: 'codex', name: 'Codex CLI', settings: '$CODEX_HOME/config.toml or ~/.codex/config.toml', format: 'TOML', snippet: codexMcp, rules: 'AGENTS.md', hook: { file: '.codex/hooks.json', snippet: codexHooks } },
  { key: 'gemini', name: 'Gemini CLI', settings: '~/.gemini/settings.json', format: 'JSON', snippet: googleMcp, rules: 'GEMINI.md' },
  { key: 'antigravity', name: 'Antigravity CLI', settings: '~/.gemini/config/mcp_config.json (or .agents/mcp_config.json in the workspace)', format: 'JSON', snippet: googleMcp, rules: 'the workspace rules' },
  { key: 'grok', name: 'Grok Build', settings: '$GROK_HOME/config.toml or ~/.grok/config.toml', format: 'TOML', snippet: grokMcp, rules: 'AGENTS.md' },
  { key: 'muse', name: 'Muse Code', settings: '~/.config/muse/settings.json', format: 'JSON', snippet: museMcp, rules: 'AGENTS.md' },
];
export const INSTRUCTIONS = instructions;

/** A block of text to paste somewhere, with a copy button. The text stays selectable when the clipboard is blocked. */
export function CopyBlock({ text, label }: { text: string; label: string }) {
  const [copied, setCopied] = useState(false);
  const timer = useRef<number | undefined>(undefined);
  const copy = async () => {
    try {
      await navigator.clipboard.writeText(text);
      setCopied(true);
      window.clearTimeout(timer.current);
      timer.current = window.setTimeout(() => setCopied(false), 1600);
    } catch { /* the text stays selectable */ }
  };
  return (
    <div className="copy-block">
      <pre className="copy-block-pre" tabIndex={0} role="region" aria-label={label}><code>{text.trimEnd()}</code></pre>
      <button type="button" className="btn btn-quiet copy-block-btn" onClick={copy} aria-label={copied ? `Copied ${label}` : `Copy ${label}`}>
        {copied ? <Check size={14} aria-hidden="true" /> : <Copy size={14} aria-hidden="true" />}{copied ? 'Copied' : 'Copy'}
      </button>
      <span className="sr-only" role="status">{copied ? `${label} copied` : ''}</span>
    </div>
  );
}

/**
 * Settings › Agent integrations: how to let an agent CLI ask Runtrace before it spends. The dashboard only shows what to
 * paste and which command to run; it never edits another program's settings. `runtrace integrations install` does that
 * from a terminal, previewing by default.
 */
export function IntegrationsPanel() {
  const [key, setKey] = useState<AgentIntegration['key']>('claude');
  const agent = AGENTS.find((a) => a.key === key) ?? AGENTS[0];
  return (
    <Panel title="Agent integrations" sub="Budget checks in agent CLIs" hint="Registering Runtrace's MCP server gives an agent the can_i_spend, report_spend and release_spend tools beside the read tools. The instructions ask it to check before expensive steps; the optional hook checks each prompt you submit.">
      <div className="integrations">
        <SelectField label="Agent" value={key} onChange={(v) => setKey(v as AgentIntegration['key'])} options={AGENTS.map((a) => ({ value: a.key, label: a.name }))} />
        <section aria-labelledby="int-install">
          <h3 id="int-install" className="command-group">1. Register the MCP server</h3>
          <p className="fine">Preview what would be added to {agent.name}&apos;s settings, then write it. Close {agent.name} first so it does not save an older copy over the change.</p>
          <div className="command-grid">
            <div><h3>Preview (changes nothing)</h3><Command text={`runtrace integrations install --agent ${agent.key} --dry-run`} /></div>
            <div><h3>Apply</h3><Command text={`runtrace integrations install --agent ${agent.key} --apply`} /></div>
          </div>
          <p className="fine">The command prints only the stanza it adds, keeps every other setting (and TOML comments), uses the full path of the runtrace program that runs it, and refuses to replace a different <code>runtrace</code> entry. Run it in a terminal on this computer: this page never changes another program&apos;s settings. To remove it, delete the <code>runtrace</code> entry.</p>
          <details className="int-manual">
            <summary>Or paste it yourself ({agent.format} in {agent.settings})</summary>
            <CopyBlock text={agent.snippet} label={`${agent.name} MCP registration`} />
            <p className="fine">Use the full path to runtrace if {agent.name} cannot find it on its PATH. With a custom configuration, make the arguments <code>{'["--config", "/absolute/path/to/runtrace.toml", "mcp", "serve"]'}</code>.</p>
          </details>
        </section>
        <section aria-labelledby="int-rules">
          <h3 id="int-rules" className="command-group">2. Add the budget instructions to {agent.rules}</h3>
          <CopyBlock text={INSTRUCTIONS} label="Budget instructions" />
        </section>
        <section aria-labelledby="int-check">
          <h3 id="int-check" className="command-group">3. Restart {agent.name} and check</h3>
          <p className="fine">Its MCP tools should include <code>can_i_spend</code>, <code>report_spend</code> and <code>release_spend</code>. Checks it makes appear under Budgets right now, with the reason for each refusal.</p>
        </section>
        {agent.hook && (
          <details className="int-manual">
            <summary>Optional: check every prompt with a hook</summary>
            <p className="fine">Keep <code>integrations/budget_hook.py</code> in a stable folder with Python 3, merge this into <code>{agent.hook.file}</code> with the script&apos;s absolute path, and adjust the estimates. If Runtrace is unreachable the hook warns and lets the prompt run.</p>
            <CopyBlock text={agent.hook.snippet} label={`${agent.name} prompt hook`} />
          </details>
        )}
      </div>
    </Panel>
  );
}
