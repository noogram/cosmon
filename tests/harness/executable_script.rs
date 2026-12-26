// SPDX-License-Identifier: AGPL-3.0-only

use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// Prepare a fixture that a test can execute directly, including as a CLI substitute.
pub(crate) fn write_script(path: impl AsRef<Path>, script: impl AsRef<str>) -> io::Result<()> {
    std::fs::write(&path, script.as_ref())?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
}
