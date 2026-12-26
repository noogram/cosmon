// SPDX-License-Identifier: AGPL-3.0-only

use nix::errno::Errno;
use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use std::fs;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use super::wait_for;

const LIMIT: Duration = Duration::from_secs(15);

/// Only a complete, positive PID written by this test can be a cleanup target.
fn recorded(root: &Path, name: &str) -> Option<Pid> {
    let line = fs::read_to_string(root.join(name)).ok()?;
    let pid = line.strip_suffix('\n')?.parse().ok()?;
    (pid > 1).then(|| Pid::from_raw(pid))
}

/// A PID can be reused after its process ended, so check what runs under it before a kill.
fn runs_fake(root: &Path, pid: Pid) -> bool {
    let Ok(output) = Command::new("ps")
        .args(["-o", "args=", "-p", &pid.to_string()])
        .output()
    else {
        return false;
    };
    let printed = String::from_utf8_lossy(&output.stdout);
    let args = printed.trim();
    args.contains(&*root.to_string_lossy()) || args == "sleep 60" || args == "sleep 120"
}

/// Installed before spawn so assertion failures also clean up the red run.
pub(super) struct Guard<'a> {
    root: &'a Path,
    driver: Option<Child>,
    reaped: bool,
}

impl<'a> Guard<'a> {
    pub(super) fn new(root: &'a Path) -> Self {
        Self {
            root,
            driver: None,
            reaped: false,
        }
    }

    pub(super) fn ready(&self, name: &str) -> Pid {
        assert!(
            wait_for(LIMIT, || recorded(self.root, name).is_some()),
            "{name}"
        );
        recorded(self.root, name).unwrap()
    }

    pub(super) fn gone(&mut self, pid: Pid) {
        assert!(
            wait_for(LIMIT, || kill(pid, None) == Err(Errno::ESRCH)),
            "agent {pid} survived"
        );
        self.reaped = true;
    }
}

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        if let Some(driver) = &mut self.driver {
            let _ = driver.kill();
            let _ = driver.wait();
        }
        for name in ["holder", "agent"] {
            if name == "agent" && self.reaped {
                continue;
            }
            if let Some(pid) = recorded(self.root, name) {
                if runs_fake(self.root, pid) {
                    let _ = kill(pid, Signal::SIGKILL);
                }
            }
        }
    }
}

/// Keep the terminal pipe open through try_wait. Child::wait would close it.
pub(super) fn terminate(adapter: &str, setup: &str, body: &str, prompt: &str, expected: i32) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut guard = Guard::new(root);
    let fake = root.join(adapter);
    super::executable_script::write_script(
        &fake,
        format!("#!/bin/sh\ntrap '' HUP\n{setup}\necho $$ > agent\n{body}\n"),
    )
    .unwrap();
    guard.driver = Some(
        Command::new(env!("CARGO_BIN_EXE_cs"))
            .env_clear()
            .env("HOME", root)
            .env("PATH", "/usr/bin:/bin")
            .current_dir(root)
            .arg(format!("{adapter}-pane"))
            .arg("--molecule-dir")
            .arg(root)
            .args(["--prompt", prompt, "--"])
            .arg(fake)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let pid = guard.ready("agent");
    if expected == 0 {
        // Only a successful dsh turn leaves the driver waiting for input.
        guard.gone(pid);
    }
    let driver = guard.driver.as_mut().unwrap();
    assert!(driver.try_wait().unwrap().is_none());
    kill(Pid::from_raw(driver.id() as i32), Signal::SIGTERM).unwrap();
    assert!(
        wait_for(LIMIT, || driver.try_wait().unwrap().is_some()),
        "driver stalled"
    );
    assert_eq!(driver.wait().unwrap().code(), Some(expected));
    assert_eq!(kill(pid, None), Err(Errno::ESRCH));
    guard.reaped = true;
    assert_eq!(
        fs::read_to_string(root.join(format!("{adapter}-exit.code"))).unwrap(),
        format!("{expected}\n")
    );
}
