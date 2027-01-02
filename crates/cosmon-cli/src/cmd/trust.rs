// SPDX-License-Identifier: AGPL-3.0-only

//! `cs trust` — grant, inspect, or revoke this repository's permission to run
//! its own repo-supplied shell strings (B5, RCE-by-clone).
//!
//! This is cosmon's `direnv allow`. Cosmon runs shell commands a repository
//! supplies — a formula's `command`/`verification` steps and the
//! `post_merge`/`pre_done` hooks in `.cosmon/config.toml`. Until the operator
//! vouches for a repository once, cosmon refuses to run any of them (see
//! [`cosmon_cli::trust`]). This command is that one-time human gesture.
//!
//! - `cs trust` — grant trust for the current repository.
//! - `cs trust --status` — report the current status without changing it.
//! - `cs trust --revoke` — remove the grant.
//!
//! The first two also name what the grant does not cover: the parts of the
//! repository's commands that cannot be resolved without running them.
//!
//! The grant is recorded in a global store (`~/.cosmon/trust/`), keyed on the
//! repository's absolute path — never inside `.cosmon/`, so a clone cannot
//! ship its own grant.

use std::path::PathBuf;

use anyhow::Result;
use cosmon_cli::trust::{self, TrustStatus, Uncovered};
use serde_json::json;

use super::Context;

/// Arguments for `cs trust`.
#[derive(clap::Args)]
pub struct Args {
    /// Report the current trust status without changing anything.
    #[arg(long, conflicts_with = "revoke")]
    pub status: bool,

    /// Revoke this repository's trust grant.
    #[arg(long)]
    pub revoke: bool,

    /// Operate on this directory instead of the current working directory.
    #[arg(long, value_name = "DIR")]
    pub dir: Option<PathBuf>,
}

/// Execute `cs trust`.
pub fn run(ctx: &Context, args: &Args) -> Result<()> {
    let start = match &args.dir {
        Some(d) => d.clone(),
        None => std::env::current_dir()?,
    };
    let store = trust::store_dir();

    if args.status {
        let st = trust::evaluate(&start, &store);
        let root = trust::repo_key_root(&start).unwrap_or_else(|| start.clone());
        let reached = if st == TrustStatus::Stale {
            trust::newly_reached(&start, &store)
        } else {
            Vec::new()
        };
        let uncovered = trust::uncovered(&start);
        if ctx.json {
            let mut line = status_json(&root, status_word(&st));
            line["uncovered"] = uncovered_json(&uncovered);
            line["newly_reached"] = json!(reached);
            println!("{line}");
            return Ok(());
        }
        println!("{}", status_human(&st, &root));
        if !reached.is_empty() {
            println!("  {}", trust::newly_reached_note(&reached));
        }
        print_uncovered(&uncovered);
        return Ok(());
    }

    if args.revoke {
        let (root, removed) = trust::revoke(&start, &store)?;
        let msg = if removed {
            format!("✓ revoked trust for {}", root.display())
        } else {
            format!("· no trust grant to revoke for {}", root.display())
        };
        if ctx.json {
            let word = if removed { "revoked" } else { "absent" };
            println!("{}", status_json(&root, word));
        } else {
            println!("{msg}");
        }
        return Ok(());
    }

    // Default action: grant.
    let root = trust::grant(&start, &store)?;
    let uncovered = trust::uncovered(&start);
    if ctx.json {
        let mut line = status_json(&root, "trusted");
        line["uncovered"] = uncovered_json(&uncovered);
        println!("{line}");
    } else {
        println!(
            "✓ trusted {} — cosmon may now run this repository's formulas and hooks",
            root.display()
        );
        print_uncovered(&uncovered);
    }
    Ok(())
}

/// Machine word for a [`TrustStatus`].
fn status_word(st: &TrustStatus) -> &'static str {
    match st {
        TrustStatus::Trusted => "trusted",
        TrustStatus::Untrusted => "untrusted",
        TrustStatus::Stale => "stale",
    }
}

/// Human sentence for a [`TrustStatus`].
fn status_human(st: &TrustStatus, root: &std::path::Path) -> String {
    match st {
        TrustStatus::Trusted => format!("✓ trusted: {}", root.display()),
        TrustStatus::Untrusted => {
            format!("✗ untrusted: {} — run `cs trust` to grant", root.display())
        }
        TrustStatus::Stale => format!(
            "⚠ stale: {} — shell surface changed since granted; run `cs trust` to re-grant",
            root.display()
        ),
    }
}

/// The fields every `--json` answer of this command carries.
fn status_json(root: &std::path::Path, status: &str) -> serde_json::Value {
    json!({ "repository": root.display().to_string(), "status": status })
}

/// The `uncovered` array of a `--json` answer, with the full command text.
fn uncovered_json(uncovered: &[Uncovered]) -> serde_json::Value {
    uncovered
        .iter()
        .map(|u| json!({ "command": u.command, "part": u.part, "reason": u.reason }))
        .collect()
}

/// Print one warning line per part of a command the grant does not cover.
fn print_uncovered(uncovered: &[Uncovered]) {
    for u in uncovered {
        println!(
            "⚠ not covered: `{}` in `{}` — {}",
            one_line(&u.part),
            one_line(&u.command),
            u.reason
        );
    }
}

/// `text` on one line of at most 100 characters. Control characters become
/// spaces: this prints what an unreviewed repository wrote, which must not be
/// able to move the cursor over the warning.
fn one_line(text: &str) -> String {
    const MAX: usize = 100;
    let clean = text.replace(char::is_control, " ");
    let line = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= MAX {
        return line;
    }
    let head: String = line.chars().take(MAX).collect();
    format!("{head}…")
}
