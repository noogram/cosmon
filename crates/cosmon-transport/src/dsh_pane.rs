// SPDX-License-Identifier: AGPL-3.0-only

//! The dsh pane driver: a readable, whisperable dsh worker that keeps dsh's
//! raw `--json` run events as a receipt (issue #244).
//!
//! dsh's headless profile answers one task per process. To keep a session
//! open, this driver runs one dsh process per turn and resumes the dsh Session
//! the first run reported:
//!
//! - the brief is the first run's task; each line typed into the pane, or
//!   pasted by `cs whisper`, becomes the next run's task, passed with
//!   `--session-id <id> -` and written on dsh's stdin. A line that arrives
//!   during a run waits for that run to exit: dsh refuses to adopt a Session
//!   another process still drives;
//! - every line dsh writes, stdout and stderr, is appended verbatim to
//!   [`RECEIPT_FILE`] and shown in the pane through [`render_event`];
//! - a run that exits non-zero (a failed or aborted turn, a quota refusal, an
//!   unusable Session) ends the session with dsh's status, written to
//!   [`EXIT_CODE_FILE`], like an agy worker whose turn fails. Ending the input
//!   (Ctrl-D, or the terminal closing) ends it with the last run's status.
//!
//! The terminal handling (line editing with no length limit, bracketed paste)
//! is the agy driver's, shared through `agy_pane::feed_messages`.
//! The renderer is display only: usage and status are read from the receipt.
//!
//! On SIGHUP or SIGTERM the CLI requests a stop. The driver sends SIGTERM
//! to its direct child, escalates to SIGKILL after five seconds and reaps it.
//! Between turns dsh keeps the last status and starts no more runs.
//! SIGKILL of the driver cannot be handled and may leave the child alive.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};

use serde_json::Value;

use crate::agy_pane::{excerpt, exit_status_code, feed_messages, wait_for_child, POLL_INTERVAL};

/// File name of the append-only receipt of dsh's `--json` run events in the
/// molecule directory. Shared with the usage reader.
pub const RECEIPT_FILE: &str = "dsh-stream.jsonl";

/// File name of the session's recorded exit status in the molecule directory.
pub const EXIT_CODE_FILE: &str = "dsh-exit.code";

/// Prefix of the line the driver prints when a run's `session` event arrives.
///
/// It is the readiness evidence `cs tackle` waits for: it exists only once
/// dsh itself has opened a Session, never from the pane merely existing.
pub const READY_PREFIX: &str = "dsh session ";

/// Inputs of one driven dsh session.
#[derive(Debug, Clone)]
pub struct DshPaneConfig {
    /// Canonical molecule directory, which holds the receipt and the exit
    /// code. It outlives the worktree.
    pub molecule_dir: PathBuf,
    /// The brief, the first run's task.
    pub prompt: String,
    /// The dsh executable.
    pub program: String,
    /// dsh's arguments for every run, before `--session-id` and `-`.
    pub arguments: Vec<String>,
}

/// Errors that stop the driver before dsh's exit status is known.
#[derive(Debug, thiserror::Error)]
pub enum DshPaneError {
    /// The receipt or the exit-code file could not be written.
    #[error("molecule directory: {0}")]
    MoleculeDir(String),
    /// dsh could not be started.
    #[error("cannot start dsh: {0}")]
    Spawn(String),
    /// Waiting for dsh failed.
    #[error("waiting for dsh: {0}")]
    Wait(String),
}

/// The arguments of one run: the session's words, the Session to resume
/// once one is known, and `-` so the task is read from stdin.
#[must_use]
pub fn run_arguments(base: &[String], session: Option<&str>) -> Vec<String> {
    let mut words = base.to_vec();
    if let Some(id) = session {
        words.push("--session-id".into());
        words.push(id.to_owned());
    }
    words.push("-".into());
    words
}

/// Display state carried between events.
#[derive(Debug, Default)]
pub struct RenderState {
    /// Tool names by call id, so a result line names its tool.
    tools: HashMap<String, String>,
    /// This run's step usage, summed for the run's closing line; `None` once
    /// a step reported no sample.
    tokens: Option<[Option<u64>; 4]>,
}

fn str_field<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn reason_text(reason: &Value) -> String {
    let kind = reason
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("no turn");
    let code = str_field(&reason["error"], "code");
    if code.is_empty() {
        kind.to_owned()
    } else {
        format!("{kind}: {code}")
    }
}

fn add_step(state: &mut RenderState, usage: Option<&Value>) {
    let step = usage.map(|u| {
        [
            "inputTokens",
            "cacheReadTokens",
            "outputTokens",
            "reasoningTokens",
        ]
        .map(|key| u.get(key).and_then(Value::as_u64))
    });
    let sum = |a: Option<u64>, b: Option<u64>| a?.checked_add(b?);
    state.tokens = match (state.tokens, step) {
        (None, Some(step)) => Some(step),
        (Some(total), Some(step)) => Some([0, 1, 2, 3].map(|i| sum(total[i], step[i]))),
        (_, None) => Some([None; 4]),
    };
}

/// Turn one line of dsh output into the text the pane shows for it.
///
/// A run opens with its Session line, assistant text shows as committed, tool
/// calls and results show one line each, each turn and each run end with a
/// status line, and a line that is not a JSON event (dsh's `dsh:` stderr
/// diagnostics) is shown as written. Step bookkeeping and reasoning show
/// nothing.
#[must_use]
pub fn render_event(line: &str, state: &mut RenderState) -> String {
    let Ok(event) = serde_json::from_str::<Value>(line) else {
        return format!("{line}\n");
    };
    match event.get("type").and_then(Value::as_str) {
        Some("session") => {
            state.tokens = None;
            format!("{READY_PREFIX}{}\n", str_field(&event, "sessionId"))
        }
        Some("text") => {
            let text = str_field(&event, "text");
            if text.ends_with('\n') {
                text.to_owned()
            } else {
                format!("{text}\n")
            }
        }
        Some("tool_call") => {
            let tool = str_field(&event, "tool");
            state
                .tools
                .insert(str_field(&event, "callId").to_owned(), tool.to_owned());
            let parameter = event
                .get("input")
                .and_then(Value::as_object)
                .and_then(|input| input.values().find_map(Value::as_str))
                .map(excerpt)
                .unwrap_or_default();
            format!("{}\n", format!("→ {tool} {parameter}").trim_end())
        }
        Some("tool_result") => {
            let tool = state
                .tools
                .remove(str_field(&event, "callId"))
                .unwrap_or_default();
            if str_field(&event, "status") == "error" {
                format!("  ✗ {tool}\n")
            } else {
                let output = excerpt(str_field(&event, "result"));
                format!("{}\n", format!("  ✓ {tool} {output}").trim_end())
            }
        }
        Some("status") => match str_field(&event, "phase") {
            "step_end" => {
                add_step(state, event.get("usage").filter(|u| u.is_object()));
                String::new()
            }
            "turn_end" => format!(
                "── turn {} {}\n",
                event
                    .get("turn")
                    .and_then(Value::as_u64)
                    .map_or_else(|| "?".to_owned(), |n| n.to_string()),
                reason_text(&event["reason"])
            ),
            _ => String::new(),
        },
        Some("final") => {
            let mut text = format!("── run {}", reason_text(&event["reason"]));
            let [input, cache, output, reasoning] = state.tokens.unwrap_or([None; 4]);
            let count = |n: Option<u64>| n.map_or_else(|| "-".to_owned(), |n| n.to_string());
            let _ = writeln!(
                text,
                " · tokens in {} cache {} out {} reasoning {}",
                count(input),
                count(cache),
                count(output),
                count(reasoning)
            );
            text
        }
        Some("error") => format!("dsh error: {}\n", str_field(&event, "message")),
        _ => String::new(),
    }
}

/// The `sessionId` of a `session` event, if this line is one.
fn session_id(line: &str) -> Option<String> {
    let event = serde_json::from_str::<Value>(line).ok()?;
    (event.get("type")?.as_str()? == "session")
        .then(|| event.get("sessionId")?.as_str().map(str::to_owned))?
        .filter(|id| !id.is_empty())
}

struct Sink {
    receipt: std::fs::File,
    output: Box<dyn Write + Send>,
    state: RenderState,
    session: Option<String>,
}

/// Copy one of dsh's output streams, line by line, into the receipt and the
/// pane. A line is written to the receipt whole, under the lock, so stdout and
/// stderr interleave by line and never inside one.
fn forward(stream: Box<dyn Read + Send>, sink: &Mutex<Sink>) {
    let mut reader = BufReader::new(stream);
    let mut raw = Vec::new();
    loop {
        raw.clear();
        match reader.read_until(b'\n', &mut raw) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        if !raw.ends_with(b"\n") {
            raw.push(b'\n');
        }
        let Ok(mut sink) = sink.lock() else { return };
        let _ = sink.receipt.write_all(&raw);
        let line = String::from_utf8_lossy(&raw);
        let line = line.trim_end_matches(['\n', '\r']);
        if sink.session.is_none() {
            sink.session = session_id(line);
        }
        let shown = render_event(line, &mut sink.state);
        let _ = sink.output.write_all(shown.as_bytes());
        let _ = sink.output.flush();
    }
}

/// Run one dsh process for `task` and return its exit status.
fn run_turn(
    config: &DshPaneConfig,
    task: String,
    sink: &Arc<Mutex<Sink>>,
    stop: &AtomicBool,
) -> Result<i32, DshPaneError> {
    let session = sink.lock().ok().and_then(|s| s.session.clone());
    let mut child = Command::new(&config.program)
        .args(run_arguments(&config.arguments, session.as_deref()))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| DshPaneError::Spawn(format!("{}: {e}", config.program)))?;
    let stdin = child.stdin.take();
    let readers: Vec<_> = [
        child
            .stdout
            .take()
            .map(|s| Box::new(s) as Box<dyn Read + Send>),
        child
            .stderr
            .take()
            .map(|s| Box::new(s) as Box<dyn Read + Send>),
    ]
    .into_iter()
    .flatten()
    .map(|stream| {
        let sink = Arc::clone(sink);
        std::thread::spawn(move || forward(stream, &sink))
    })
    .collect();
    // A blocked task write must not prevent the waiting thread from stopping dsh.
    if let Some(mut stdin) = stdin {
        std::thread::spawn(move || {
            let _ = stdin.write_all(task.as_bytes());
        });
    }
    let status =
        wait_for_child(child, &readers, stop).map_err(|e| DshPaneError::Wait(e.to_string()))?;
    Ok(exit_status_code(status))
}

/// Run one dsh session in the current terminal and return its exit status.
///
/// `input` is the terminal (the pane), `output` the pane's display, and
/// `echo` receives the typed characters when the caller has turned the
/// terminal's own echo off. The session ends when a run exits non-zero, or
/// when `input` ends after the last run. `input` is read on a thread that is
/// abandoned when the session ends, so a caller should exit the process with
/// the returned status rather than wait on the terminal.
///
/// # Errors
///
/// Returns [`DshPaneError`] when the receipt cannot be opened, dsh cannot be
/// started or waited for, or the exit code cannot be recorded.
pub fn run(
    config: &DshPaneConfig,
    input: impl Read + Send + 'static,
    output: impl Write + Send + 'static,
    echo: Option<Box<dyn Write + Send>>,
) -> Result<i32, DshPaneError> {
    run_with_stop(config, input, output, echo, &AtomicBool::new(false))
}

/// Like [`run`], with a one-way stop flag so the CLI can request shutdown
/// while the terminal or a child pipe is blocked.
///
/// # Errors
///
/// As for [`run`]. During shutdown a failed status write leaves the child's
/// exit code intact.
pub fn run_with_stop(
    config: &DshPaneConfig,
    input: impl Read + Send + 'static,
    output: impl Write + Send + 'static,
    echo: Option<Box<dyn Write + Send>>,
    stop: &AtomicBool,
) -> Result<i32, DshPaneError> {
    let exit_file = config.molecule_dir.join(EXIT_CODE_FILE);
    match std::fs::remove_file(&exit_file) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(DshPaneError::MoleculeDir(e.to_string())),
    }
    let receipt = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(config.molecule_dir.join(RECEIPT_FILE))
        .map_err(|e| DshPaneError::MoleculeDir(e.to_string()))?;
    let sink = Arc::new(Mutex::new(Sink {
        receipt,
        output: Box::new(output),
        state: RenderState::default(),
        session: None,
    }));

    let (sender, messages) = mpsc::channel::<String>();
    std::thread::spawn(move || feed_messages(input, echo, |m| sender.send(m).is_ok()));

    let mut next = Some(config.prompt.clone()).filter(|p| !p.trim().is_empty());
    let mut code = 0;
    while !stop.load(Ordering::Relaxed) {
        let task = match next.take() {
            Some(brief) => brief,
            None => match messages.recv_timeout(POLL_INTERVAL) {
                Ok(message) => message,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            },
        };
        if stop.load(Ordering::Relaxed) {
            break;
        }
        code = run_turn(config, task, &sink, stop)?;
        if code != 0 {
            break;
        }
    }
    if let Err(e) = std::fs::write(&exit_file, format!("{code}\n")) {
        if !stop.load(Ordering::Relaxed) {
            return Err(DshPaneError::MoleculeDir(e.to_string()));
        }
    }
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executable_script::write_script;

    fn render_all(lines: &[&str]) -> String {
        let mut state = RenderState::default();
        lines.iter().map(|l| render_event(l, &mut state)).collect()
    }

    #[test]
    fn a_run_shows_its_session_text_tools_and_closing_counts() {
        let shown = render_all(&[
            r#"{"type":"session","sessionId":"session-1","cwd":"/w"}"#,
            r#"{"type":"status","phase":"turn_start","turn":1}"#,
            r#"{"type":"thinking","text":"hidden reasoning"}"#,
            r#"{"type":"tool_call","callId":"c1","tool":"read","input":{"path":"src/lib.rs"}}"#,
            r#"{"type":"tool_result","callId":"c1","status":"completed","result":"fn main() {}\nmore"}"#,
            r#"{"type":"status","phase":"step_end","turn":1,"step":1,"usage":{"inputTokens":3,"outputTokens":2,"cacheReadTokens":7}}"#,
            r#"{"type":"text","text":"Done."}"#,
            r#"{"type":"status","phase":"step_end","turn":1,"step":2,"usage":{"inputTokens":1,"outputTokens":1,"cacheReadTokens":0}}"#,
            r#"{"type":"status","phase":"turn_end","turn":1,"reason":{"kind":"completed"}}"#,
            r#"{"type":"final","sessionId":"session-1","reason":{"kind":"completed"},"text":"Done."}"#,
        ]);
        assert_eq!(
            shown,
            "dsh session session-1\n→ read src/lib.rs\n  ✓ read fn main() {}…\nDone.\n\
             ── turn 1 completed\n── run completed · tokens in 4 cache 7 out 3 reasoning -\n"
        );
    }

    #[test]
    fn a_failed_tool_an_error_reason_and_a_step_without_usage() {
        let shown = render_all(&[
            r#"{"type":"tool_call","callId":"c","tool":"bash","input":{}}"#,
            r#"{"type":"tool_result","callId":"c","status":"error","result":"boom"}"#,
            r#"{"type":"status","phase":"step_end","turn":1,"step":1}"#,
            r#"{"type":"final","reason":{"kind":"error","error":{"code":"QUOTA","message":"m"}},"text":""}"#,
            r#"{"type":"final","reason":null,"text":""}"#,
        ]);
        assert_eq!(
            shown,
            "→ bash\n  ✗ bash\n── run error: QUOTA · tokens in - cache - out - reasoning -\n\
             ── run no turn · tokens in - cache - out - reasoning -\n"
        );
    }

    #[test]
    fn a_new_run_restarts_the_closing_counts() {
        let shown = render_all(&[
            r#"{"type":"status","phase":"step_end","usage":{"inputTokens":9,"outputTokens":9}}"#,
            r#"{"type":"session","sessionId":"s","cwd":"/w"}"#,
            r#"{"type":"status","phase":"step_end","usage":{"inputTokens":1,"outputTokens":2}}"#,
            r#"{"type":"final","reason":{"kind":"completed"},"text":""}"#,
        ]);
        assert!(
            shown.ends_with("── run completed · tokens in 1 cache - out 2 reasoning -\n"),
            "{shown}"
        );
    }

    #[test]
    fn stderr_and_driver_errors_are_shown_as_text() {
        assert_eq!(
            render_all(&[
                "dsh: QUOTA: balance",
                r#"{"type":"error","message":"no such session"}"#
            ]),
            "dsh: QUOTA: balance\ndsh error: no such session\n"
        );
    }

    #[test]
    fn the_session_id_comes_only_from_a_session_event() {
        assert_eq!(
            session_id(r#"{"type":"session","sessionId":"session-9"}"#).as_deref(),
            Some("session-9")
        );
        assert_eq!(
            session_id(r#"{"type":"final","sessionId":"session-9"}"#),
            None
        );
        assert_eq!(session_id(r#"{"type":"session","sessionId":""}"#), None);
        assert_eq!(session_id("session-9"), None);
    }

    #[test]
    fn a_resume_names_the_session_before_the_stdin_marker() {
        let base = vec!["--profile".to_owned(), "headless".to_owned()];
        assert_eq!(run_arguments(&base, None), ["--profile", "headless", "-"]);
        assert_eq!(
            run_arguments(&base, Some("session-1")),
            ["--profile", "headless", "--session-id", "session-1", "-"]
        );
    }

    /// A writer the test can read back after the driver is done with it.
    #[derive(Clone, Default)]
    struct Shared(Arc<Mutex<Vec<u8>>>);

    impl Write for Shared {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Shared {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }
    }

    /// A fake headless dsh: records its argv (one line per run) and its stdin
    /// task, opens with a `session` event (the resumed id, or `session-new`),
    /// and exits 0 unless the task says `fail`.
    fn fake_dsh(dir: &std::path::Path) -> DshPaneConfig {
        let script = dir.join("dsh");
        write_script(
            &script,
            format!(
                "#!/bin/sh\n\
                 echo \"$*\" >> '{d}/argv'\n\
                 sid=session-new\n\
                 while [ $# -gt 0 ]; do [ \"$1\" = --session-id ] && sid=$2; shift; done\n\
                 task=$(cat)\n\
                 printf '%s\\0' \"$task\" >> '{d}/tasks'\n\
                 printf '{{\"type\":\"session\",\"sessionId\":\"%s\",\"cwd\":\"/w\"}}\\n' \"$sid\"\n\
                 case \"$task\" in fail*) echo 'dsh: QUOTA: no balance' >&2; exit 1;; esac\n\
                 printf '%s\\n' '{{\"type\":\"final\",\"sessionId\":\"x\",\"reason\":{{\"kind\":\"completed\"}},\"text\":\"ok\"}}'\n",
                d = dir.display()
            ),
        )
        .unwrap();
        DshPaneConfig {
            molecule_dir: dir.to_path_buf(),
            prompt: "- the brief".into(),
            program: script.to_string_lossy().into_owned(),
            arguments: vec!["--profile".into(), "headless".into(), "--json".into()],
        }
    }

    fn tasks(dir: &std::path::Path) -> Vec<String> {
        std::fs::read(dir.join("tasks"))
            .unwrap_or_default()
            .split(|b| *b == 0)
            .filter(|t| !t.is_empty())
            .map(|t| String::from_utf8_lossy(t).into_owned())
            .collect()
    }

    #[test]
    fn run_resumes_the_first_session_for_each_later_line_and_keeps_the_receipt() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(EXIT_CODE_FILE), "stale\n").unwrap();
        std::fs::write(dir.path().join(RECEIPT_FILE), "earlier\n").unwrap();
        let config = fake_dsh(dir.path());
        let out = Shared::default();
        let input = std::io::Cursor::new(b"\n  \nnext\r\x1b[200~a\rb\x1b[201~\r".to_vec());
        let code = run(&config, input, out.clone(), None).unwrap();

        assert_eq!(code, 0);
        assert_eq!(
            std::fs::read_to_string(dir.path().join(EXIT_CODE_FILE)).unwrap(),
            "0\n"
        );
        assert_eq!(tasks(dir.path()), ["- the brief", "next", "a\nb"]);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("argv")).unwrap(),
            "--profile headless --json -\n\
             --profile headless --json --session-id session-new -\n\
             --profile headless --json --session-id session-new -\n",
            "the brief starts a Session, every later line resumes it"
        );
        let receipt = std::fs::read_to_string(dir.path().join(RECEIPT_FILE)).unwrap();
        assert!(receipt.starts_with("earlier\n"), "{receipt}");
        assert_eq!(receipt.matches("\"type\":\"final\"").count(), 3);
        let shown = out.text();
        assert!(shown.contains("dsh session session-new\n"), "{shown}");
        assert_eq!(shown.matches("── run completed").count(), 3, "{shown}");
        assert!(!shown.contains("{\"type\""), "{shown}");
    }

    #[test]
    fn a_failed_run_ends_the_session_with_dshs_status() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = fake_dsh(dir.path());
        config.prompt = "fail now".into();
        let (terminal, kept_open) = std::os::unix::net::UnixStream::pair().unwrap();
        let out = Shared::default();
        let (done, outcome) = std::sync::mpsc::channel();
        let (cfg, shown) = (config.clone(), out.clone());
        std::thread::spawn(move || {
            let _ = done.send(run(&cfg, terminal, shown, None));
        });
        let code = outcome
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("run must end when a dsh run fails")
            .unwrap();
        drop(kept_open);
        assert_eq!(code, 1);
        assert_eq!(
            std::fs::read_to_string(dir.path().join(EXIT_CODE_FILE)).unwrap(),
            "1\n"
        );
        assert!(
            out.text().contains("dsh: QUOTA: no balance\n"),
            "{}",
            out.text()
        );
    }

    #[test]
    fn run_without_a_brief_waits_for_the_terminal() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = fake_dsh(dir.path());
        config.prompt = "   ".into();
        let code = run(
            &config,
            std::io::Cursor::new(b"first\n".to_vec()),
            Shared::default(),
            None,
        )
        .unwrap();
        assert_eq!(code, 0);
        assert_eq!(tasks(dir.path()), ["first"]);
    }

    #[test]
    fn a_session_with_no_runs_records_status_zero() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = fake_dsh(dir.path());
        config.prompt = String::new();
        let code = run(
            &config,
            std::io::Cursor::new(b"\x04".to_vec()),
            Shared::default(),
            None,
        )
        .unwrap();
        assert_eq!(code, 0);
        assert!(tasks(dir.path()).is_empty());
        assert_eq!(
            std::fs::read_to_string(dir.path().join(EXIT_CODE_FILE)).unwrap(),
            "0\n"
        );
    }

    #[test]
    fn run_reports_a_dsh_that_cannot_start() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = fake_dsh(dir.path());
        config.program = dir.path().join("missing").to_string_lossy().into_owned();
        let err = run(&config, std::io::empty(), Shared::default(), None).unwrap_err();
        assert!(matches!(err, DshPaneError::Spawn(_)), "{err}");
    }

    #[test]
    fn run_refuses_a_molecule_dir_it_cannot_write() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = fake_dsh(dir.path());
        config.molecule_dir = dir.path().join("absent");
        let err = run(&config, std::io::empty(), Shared::default(), None).unwrap_err();
        assert!(matches!(err, DshPaneError::MoleculeDir(_)), "{err}");
    }

    #[test]
    fn a_stale_exit_code_that_cannot_be_removed_stops_before_dsh_starts() {
        let dir = tempfile::tempdir().unwrap();
        // A directory where the exit-code file goes cannot be removed as a file.
        std::fs::create_dir(dir.path().join(EXIT_CODE_FILE)).unwrap();
        let config = fake_dsh(dir.path());
        let err = run(&config, std::io::empty(), Shared::default(), None).unwrap_err();
        assert!(matches!(err, DshPaneError::MoleculeDir(_)), "{err}");
        assert!(
            tasks(dir.path()).is_empty(),
            "dsh must not run when the previous exit code cannot be cleared"
        );
    }

    #[test]
    fn every_receipt_line_is_whole_including_an_unterminated_last_one() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = fake_dsh(dir.path());
        write_script(
            &config.program,
            "#!/bin/sh\ncat >/dev/null\n\
             printf '%s\\n' '{\"type\":\"session\",\"sessionId\":\"s\"}'\n\
             printf 'dsh: no newline' >&2\n",
        )
        .unwrap();
        config.prompt = "brief".into();
        let code = run(&config, std::io::empty(), Shared::default(), None).unwrap();
        assert_eq!(code, 0);
        let receipt = std::fs::read_to_string(dir.path().join(RECEIPT_FILE)).unwrap();
        let mut lines: Vec<&str> = receipt.split_inclusive('\n').collect();
        lines.sort_unstable();
        assert_eq!(
            lines,
            [
                "dsh: no newline\n",
                "{\"type\":\"session\",\"sessionId\":\"s\"}\n"
            ],
            "{receipt:?}"
        );
    }
}
