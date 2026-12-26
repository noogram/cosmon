// SPDX-License-Identifier: AGPL-3.0-only

//! `cs agy-pane` — internal pane driver of an agy worker (issue #240).
//!
//! `cs tackle --adapter agy` runs this in the worker's tmux pane; nobody types
//! it. It keeps agy's session open in the pane, forwards each line typed or
//! whispered into the pane as the next turn, appends agy's raw `stream-json`
//! output to `<mol>/agy-stream.jsonl` and shows it readably, then exits with
//! agy's status. The behaviour lives in [`cosmon_transport::agy_pane`].

use std::io::{IsTerminal as _, Write as _};
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use tokio::signal::unix::{signal, SignalKind};

/// Launch inputs, built by `cosmon_transport::agy::build_agy_command`.
#[derive(clap::Args)]
pub struct Args {
    /// Canonical molecule directory: receives the receipt and the exit code.
    #[arg(long)]
    pub molecule_dir: PathBuf,
    /// The brief, sent as the session's first message. It may begin with a
    /// hyphen (a Markdown list), so it is never parsed as an option.
    #[arg(long, allow_hyphen_values = true)]
    pub prompt: Option<String>,
    /// The agy executable followed by its arguments, after `--`.
    #[arg(last = true, required = true)]
    pub command: Vec<String>,
}

/// Bracketed-paste mode on: a whisper pasted with tmux's `-p` then arrives
/// between markers and stays one message, line breaks included.
const BRACKETED_PASTE_ON: &str = "\u{1b}[?2004h";

/// Run the session and exit with agy's status.
///
/// The process exits here, rather than returning, because the thread reading
/// the terminal is still blocked on it when agy ends.
pub fn run(args: &Args) -> anyhow::Result<()> {
    let (program, arguments) = args
        .command
        .split_first()
        .ok_or_else(|| anyhow::anyhow!("agy-pane: no agy command after `--`"))?;
    let config = cosmon_transport::agy_pane::AgyPaneConfig {
        molecule_dir: args.molecule_dir.clone(),
        prompt: args.prompt.clone().unwrap_or_default(),
        program: program.clone(),
        arguments: arguments.to_vec(),
    };
    let stop = pane_stop()?;
    let outcome = drive_terminal(|stdin, stdout, echo| {
        cosmon_transport::agy_pane::run_with_stop(&config, stdin, stdout, echo, &stop)
    });
    let code = outcome.map_err(|e| anyhow::anyhow!("agy-pane: {e}"))?;
    std::process::exit(code)
}

/// Run a pane driver on this process's terminal: bracketed paste on, the
/// terminal out of canonical mode (the driver echoes and edits lines itself,
/// with no line-length cap, since a long whisper was otherwise dropped by the
/// terminal), and the terminal restored afterwards. Shared by the agy and dsh
/// pane drivers.
pub(crate) fn drive_terminal<E>(
    run: impl FnOnce(
        std::io::Stdin,
        std::io::Stdout,
        Option<Box<dyn std::io::Write + Send>>,
    ) -> Result<i32, E>,
) -> Result<i32, E> {
    let stdin = std::io::stdin();
    let terminal = stdin.is_terminal();
    if terminal {
        let _ = std::io::stdout().write_all(BRACKETED_PASTE_ON.as_bytes());
    }
    let saved = if terminal {
        cosmon_transport::agy_pane::take_terminal(std::io::stdin())
    } else {
        None
    };
    let echo: Option<Box<dyn std::io::Write + Send>> = saved
        .as_ref()
        .map(|_| Box::new(std::io::stdout()) as Box<dyn std::io::Write + Send>);
    let outcome = run(stdin, std::io::stdout(), echo);
    if let Some(saved) = &saved {
        cosmon_transport::agy_pane::restore_terminal(std::io::stdin(), saved);
    }
    outcome
}

/// Subscribe before spawn without blocking signals in the child. Only the
/// waiting thread knows whether the PID still belongs to our child.
pub(crate) fn pane_stop() -> std::io::Result<Arc<AtomicBool>> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()?;
    let (mut hangup, mut terminate) = {
        let _entered = runtime.enter();
        (
            signal(SignalKind::hangup())?,
            signal(SignalKind::terminate())?,
        )
    };
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    std::thread::Builder::new().spawn(move || {
        runtime.block_on(async {
            tokio::select! {
                _ = hangup.recv() => {},
                _ = terminate.recv() => {},
            }
        });
        flag.store(true, Ordering::Relaxed);
    })?;
    Ok(stop)
}
