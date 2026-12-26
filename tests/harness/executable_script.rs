// SPDX-License-Identifier: AGPL-3.0-only

use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, Stdio};

/// Keep the script's write descriptor out of the test process. Otherwise a
/// sibling spawn can inherit it and make direct exec fail with ETXTBSY.
pub(crate) fn write_script(path: impl AsRef<Path>, script: impl AsRef<str>) -> io::Result<()> {
    let path = path.as_ref();
    let mut child = Command::new("/bin/sh")
        .args(["-c", r#"/bin/cat > "$1" && exec /bin/chmod 755 "$1""#, "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()?;

    // wait closes stdin and reaps the writer even if the pipe broke.
    let sent = child
        .stdin
        .as_mut()
        .ok_or_else(|| io::Error::other("missing script writer stdin"))
        .and_then(|stdin| stdin.write_all(script.as_ref().as_bytes()));
    let status = child.wait()?;
    sent?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "writing executable {} failed with {status}",
            path.display()
        )));
    }
    Ok(())
}
