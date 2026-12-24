// SPDX-License-Identifier: AGPL-3.0-only

//! Fake harness binaries shared by the adapter tests (issue #258).
//!
//! Each fake is a POSIX `sh` script that stands in for one external harness
//! on `PATH`: it answers `--version`, prints the output its adapter's
//! readiness probe accepts, and writes what it received under a `record`
//! directory, so a test reads what cosmon sent instead of trusting its own
//! account of it. The scripts must run under `dash` too, since CI runs Linux:
//! no `\x` escapes in `printf` (octal only), no `exec -a`, no arrays.
//!
//! What each fake records:
//!
//! - `argv`: the words of its last launch, NUL-separated (`argv.<n>` per run
//!   for dsh, which starts one process per turn);
//! - `stdin`: the lines typed or pasted into it, one per line (agy: one JSON
//!   message per line; dsh: `task.<n>` per run).
//!
//! Every test target that includes this module uses a subset of it.
#![allow(dead_code)]

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

/// The dsh fixtures: one completed turn and one quota refusal.
pub const DSH_FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/dsh");
/// The Session id the dsh fake reports for a fresh run.
pub const DSH_SESSION: &str = "session-fixture-1";
/// A task containing this word makes the dsh fake answer with a quota refusal.
pub const DSH_QUOTA_MARKER: &str = "force-quota-refusal";

/// Write `script` as the executable `bin/<name>` and return its path.
pub fn executable(bin: &Path, name: &str, script: &str) -> PathBuf {
    fs::create_dir_all(bin).expect("bin dir");
    let path = bin.join(name);
    fs::write(&path, script).expect("fake harness");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("executable");
    path
}

/// The words of the fake's last launch (`argv`), or of run `n` (`argv.<n>`).
pub fn recorded_argv(record: &Path, file: &str) -> Vec<String> {
    fs::read(record.join(file))
        .unwrap_or_default()
        .split(|b| *b == 0)
        .filter(|w| !w.is_empty())
        .map(|w| String::from_utf8_lossy(w).into_owned())
        .collect()
}

/// A fake claude in its interactive TUI.
///
/// It answers the model probe (`claude -p …`, print mode) as available, shows
/// the composer prompt the readiness probe waits for, then reads lines with
/// echo off, so a pasted brief does not stay on screen as an unsubmitted
/// composer. On the first line it writes one assistant turn to the session log
/// Claude Code keeps under its config root (`projects/<cwd with every
/// non-alphanumeric byte as '-'>/`), naming `realized_model`, which is what
/// cosmon's realized-model watcher reads. It writes the log under both the
/// logical and the physical working directory, since the two differ under a
/// symlinked temp dir (macOS `/var` → `/private/var`).
///
/// A claude dispatch is refused without a credential to launch under, so the
/// fake also writes a placeholder OAuth credential into `home/.claude`.
pub fn fake_claude(bin: &Path, record: &Path, home: &Path, realized_model: &str) {
    fs::create_dir_all(record).expect("record dir");
    let claude_home = home.join(".claude");
    fs::create_dir_all(&claude_home).expect("claude home");
    fs::write(
        claude_home.join(".credentials.json"),
        r#"{"claudeAiOauth":{"accessToken":"fake","refreshToken":"fake","expiresAt":4102444800000}}"#,
    )
    .expect("placeholder credential");
    executable(
        bin,
        "claude",
        &format!(
            r#"#!/bin/sh
rec='{rec}'
if [ "$1" = --version ]; then echo 9.9.9-fake; exit 0; fi
for a in "$@"; do [ "$a" = -p ] && exit 0; done
printf '%s\n%s\n' "${{COSMON_MOL_DIR-}}" "${{COSMON_PARENT_MOL_ID-}}" > "$rec/environment"
printf '%s\0' "$@" > "$rec/argv"
stty -echo 2>/dev/null
printf '\342\235\257 Type your message\n'
turn=0
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$rec/stdin"
  if [ $turn = 0 ]; then
    turn=1
    cfg="${{CLAUDE_CONFIG_DIR:-$HOME/.claude}}"
    for d in "$PWD" "$(pwd -P)"; do
      dir="$cfg/projects/$(printf '%s' "$d" | tr -c 'A-Za-z0-9' '-')"
      mkdir -p "$dir"
      printf '%s\n' '{{"type":"assistant","message":{{"model":"{realized_model}","role":"assistant","content":[{{"type":"text","text":"done"}}]}}}}' > "$dir/conformance.jsonl"
    done
  fi
done
"#,
            rec = record.display(),
        ),
    );
}

/// A fake codex in its interactive TUI.
///
/// It prints the banner codex's readiness probe looks for, then reads lines
/// with echo off. On the first line it writes a rollout under
/// `$HOME/.codex/sessions/` whose `session_meta` names its working directory
/// and whose `turn_context` names `realized_model`, the two lines cosmon's
/// realized-model watcher joins on (logical and physical cwd, as for claude).
pub fn fake_codex(bin: &Path, record: &Path, realized_model: &str) {
    fs::create_dir_all(record).expect("record dir");
    executable(
        bin,
        "codex",
        &format!(
            r#"#!/bin/sh
rec='{rec}'
if [ "$1" = --version ]; then echo codex-cli 9.9.9-fake; exit 0; fi
printf '%s\n%s\n' "${{COSMON_MOL_DIR-}}" "${{COSMON_PARENT_MOL_ID-}}" > "$rec/environment"
printf '%s\0' "$@" > "$rec/argv"
stty -echo 2>/dev/null
printf 'OpenAI Codex (fake)\n'
turn=0
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$rec/stdin"
  if [ $turn = 0 ]; then
    turn=1
    dir="$HOME/.codex/sessions/conformance"
    mkdir -p "$dir"
    n=0
    for d in "$PWD" "$(pwd -P)"; do
      n=$((n+1))
      printf '%s\n%s\n' \
        '{{"type":"session_meta","payload":{{"cwd":"'"$d"'","session_id":"conformance-'$n'"}}}}' \
        '{{"type":"turn_context","payload":{{"model":"{realized_model}"}}}}' > "$dir/rollout-$n.jsonl"
    done
  fi
done
"#,
            rec = record.display(),
        ),
    );
}

/// A fake opencode: one `opencode run`, then it exits 0.
///
/// It prints the run preamble (`> <mode> · <model>`, opencode 2.2.5 and
/// later) that the readiness probe accepts, then ends its run only once the
/// test creates `record/release`, so the probe never races a fixed sleep.
pub fn fake_opencode(bin: &Path, record: &Path) {
    fs::create_dir_all(record).expect("record dir");
    executable(
        bin,
        "opencode",
        &format!(
            r#"#!/bin/sh
rec='{rec}'
if [ "$1" = --version ]; then echo 9.9.9-fake; exit 0; fi
printf '%s\n%s\n' "${{COSMON_MOL_DIR-}}" "${{COSMON_PARENT_MOL_ID-}}" > "$rec/environment"
printf '%s\0' "$@" > "$rec/argv"
printf '> build \302\267 fake/model\n'
while [ ! -e "$rec/release" ]; do sleep 1; done
exit 0
"#,
            rec = record.display(),
        ),
    );
}

/// A fake aider: one `aider --message '<prompt>'` run, then it exits 0.
///
/// It prints the banner aider's readiness probe accepts, then ends its run
/// only once the test creates `record/release`.
pub fn fake_aider(bin: &Path, record: &Path) {
    fs::create_dir_all(record).expect("record dir");
    executable(
        bin,
        "aider",
        &format!(
            r#"#!/bin/sh
rec='{rec}'
if [ "$1" = --version ]; then echo aider 0.0-fake; exit 0; fi
printf '%s\n%s\n' "${{COSMON_MOL_DIR-}}" "${{COSMON_PARENT_MOL_ID-}}" > "$rec/environment"
printf '%s\0' "$@" > "$rec/argv"
printf 'Aider v0.0-fake\nmodel: fake\n'
while [ ! -e "$rec/release" ]; do sleep 1; done
exit 0
"#,
            rec = record.display(),
        ),
    );
}

/// A fake agy in multi-turn print mode.
///
/// It writes an `init` frame, then answers each input line with a tool call,
/// agent text and a `result` whose usage covers the session so far (100 input
/// tokens per turn). With `quota` it answers the first message with that
/// receipt and exits 3 at once, as agy does on a quota refusal. When its input
/// closes it exits with `exit_code`.
pub fn fake_agy(bin: &Path, record: &Path, exit_code: i32, quota: Option<&Path>) -> PathBuf {
    fs::create_dir_all(record).expect("record dir");
    let quota_branch = quota.map_or_else(String::new, |q| {
        format!("  cat '{}'; exit 3\n", q.display())
    });
    let script = format!(
        r#"#!/bin/sh
if [ "$1" = --version ]; then printf '1.5.19-fake\n'; exit 0; fi
printf '%s\n%s\n' "${{COSMON_MOL_DIR-}}" "${{COSMON_PARENT_MOL_ID-}}" > '{rec}/environment'
printf '%s\0' "$@" > '{rec}/argv'
printf '%s\n' '{{"event":"init","conversation_id":"fake-1","init":{{"model":"fake-model","tools":["read_file"]}}}}'
n=0
while IFS= read -r line; do
  n=$((n+1))
  printf '%s\n' "$line" >> '{rec}/stdin'
{quota_branch}  printf '{{"event":"step_update","step_update":{{"state":"ACTIVE","step_type":"tool","tool_name":"read_file","tool_info":{{"name":"read_file","parameters":{{"Path":"/w/f%d.rs"}}}}}}}}\n' "$n"
  printf '{{"event":"step_update","step_update":{{"state":"ACTIVE","step_type":"agent_response","text_delta":"reply %d"}}}}\n' "$n"
  printf '{{"event":"step_update","step_update":{{"state":"DONE","step_type":"agent_response","text_delta":""}}}}\n'
  printf '{{"event":"result","result":{{"conversation_id":"fake-1","status":"SUCCESS","num_turns":%d,"usage":{{"input_tokens":%d,"output_tokens":%d,"thinking_tokens":0,"cache_read_tokens":%d}}}}}}\n' "$n" $((n*100)) $((n*10)) $((n*1000))
done
echo "fake agy: input closed" >&2
exit {exit_code}
"#,
        rec = record.display(),
    );
    executable(bin, "agy", &script)
}

/// A fake dsh: one process per turn, each answering with the fixture turn.
///
/// Runs are counted in `record/runs`; run `n` records `argv.<n>` and the task
/// it read on stdin as `task.<n>`. A task containing [`DSH_QUOTA_MARKER`] is
/// answered with the quota fixture and exit 1. The reported version is the
/// content of `bin/dsh.version`, or the tested version when absent.
pub fn fake_dsh(bin: &Path, record: &Path) -> PathBuf {
    fs::create_dir_all(record).expect("record dir");
    let script = format!(
        r#"#!/bin/sh
if [ "$1" = --version ]; then cat '{bin}/dsh.version' 2>/dev/null || echo 0.2.3-alpha.3; exit 0; fi
n=$(( $(cat '{rec}/runs' 2>/dev/null || echo 0) + 1 )); echo $n > '{rec}/runs'
printf '%s\n%s\n' "${{COSMON_MOL_DIR-}}" "${{COSMON_PARENT_MOL_ID-}}" > '{rec}/environment'
printf '%s\0' "$@" > '{rec}/argv.'$n
sid={DSH_SESSION}
prev=; for a in "$@"; do [ "$prev" = --session-id ] && sid=$a; prev=$a; done
cat > '{rec}/task.'$n
printf '{{"type":"session","sessionId":"%s","cwd":"%s"}}\n' "$sid" "$PWD"
fixture='{fx}/turn.jsonl'; code=0
if grep -q {DSH_QUOTA_MARKER} '{rec}/task.'$n; then fixture='{fx}/quota.jsonl'; code=1; fi
sed "s/SID/$sid/" "$fixture"
[ $code = 0 ] || echo 'dsh: QUOTA: fixture: HTTP 402 balance exhausted' >&2
exit $code
"#,
        bin = bin.display(),
        rec = record.display(),
        fx = DSH_FIXTURES,
    );
    executable(bin, "dsh", &script)
}
