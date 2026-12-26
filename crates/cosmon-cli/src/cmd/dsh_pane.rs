// SPDX-License-Identifier: AGPL-3.0-only

//! `cs dsh-pane` — internal pane driver of a dsh worker (issue #244).
//!
//! `cs tackle --adapter dsh` runs this in the worker's tmux pane; nobody types
//! it. It runs one `dsh --profile headless --json` process per turn, resuming
//! the first run's dsh Session for each line typed or whispered into the pane,
//! appends dsh's raw run events to `<mol>/dsh-stream.jsonl` and shows them
//! readably, then exits with dsh's status. The behaviour lives in
//! [`cosmon_transport::dsh_pane`].

use std::path::PathBuf;

/// Launch inputs, built by `cosmon_transport::dsh::build_dsh_command`.
#[derive(clap::Args)]
pub struct Args {
    /// Canonical molecule directory: receives the receipt and the exit code.
    #[arg(long)]
    pub molecule_dir: PathBuf,
    /// The brief, the first run's task. It may begin with a hyphen (a
    /// Markdown list), so it is never parsed as an option.
    #[arg(long, allow_hyphen_values = true)]
    pub prompt: Option<String>,
    /// The dsh executable followed by the arguments of every run, after `--`.
    #[arg(last = true, required = true)]
    pub command: Vec<String>,
}

/// Run the session and exit with dsh's status.
///
/// The process exits here, rather than returning, because the thread reading
/// the terminal is still blocked on it when the session ends.
pub fn run(args: &Args) -> anyhow::Result<()> {
    let (program, arguments) = args
        .command
        .split_first()
        .ok_or_else(|| anyhow::anyhow!("dsh-pane: no dsh command after `--`"))?;
    let config = cosmon_transport::dsh_pane::DshPaneConfig {
        molecule_dir: args.molecule_dir.clone(),
        prompt: args.prompt.clone().unwrap_or_default(),
        program: program.clone(),
        arguments: arguments.to_vec(),
    };
    let stop = super::agy_pane::pane_stop()?;
    let outcome = super::agy_pane::drive_terminal(|stdin, stdout, echo| {
        cosmon_transport::dsh_pane::run_with_stop(&config, stdin, stdout, echo, &stop)
    });
    let code = outcome.map_err(|e| anyhow::anyhow!("dsh-pane: {e}"))?;
    std::process::exit(code)
}
