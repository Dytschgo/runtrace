//! Opt-in MCP registration for other local clients.
use anyhow::{Context, Result};
use clap::{Subcommand, ValueEnum};
use std::{io, path::Path};
use t3ui_core::integrations::{self, Agent as TargetAgent};

#[derive(Subcommand)]
pub enum Action {
    /// Preview an MCP registration. Use --apply to write the proposed change.
    Install {
        #[arg(long, value_enum)]
        agent: Agent,
        #[arg(long, conflicts_with = "apply")]
        dry_run: bool,
        #[arg(long)]
        apply: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
pub enum Agent {
    #[value(alias = "claude-code")]
    Claude,
    Codex,
    Gemini,
    Antigravity,
    Grok,
    Muse,
}

impl From<Agent> for TargetAgent {
    fn from(value: Agent) -> Self {
        match value {
            Agent::Claude => Self::Claude,
            Agent::Codex => Self::Codex,
            Agent::Gemini => Self::Gemini,
            Agent::Antigravity => Self::Antigravity,
            Agent::Grok => Self::Grok,
            Agent::Muse => Self::Muse,
        }
    }
}

pub fn run(action: Action, config: Option<&Path>) -> Result<()> {
    let Action::Install { agent, apply, .. } = action;
    let agent: TargetAgent = agent.into();
    let home = integrations::user_home()?;
    let target = agent.target(&home, |key| std::env::var_os(key));
    let executable = std::env::current_exe()?;
    let command = executable
        .to_str()
        .context("Runtrace executable path is not UTF-8")?;
    let config = config.map(std::path::absolute).transpose()?;
    let mut args = Vec::new();
    if let Some(path) = &config {
        args.extend([
            "--config",
            path.to_str().context("Runtrace config path is not UTF-8")?,
        ]);
    }
    args.extend(["mcp", "serve"]);
    integrations::install(
        agent,
        &target,
        command,
        &args,
        apply,
        &mut io::stdout().lock(),
    )?;
    Ok(())
}
