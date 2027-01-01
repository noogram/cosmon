// SPDX-License-Identifier: AGPL-3.0-only

//! The paths git lists, byte for byte.
//!
//! Left to its defaults, git quotes a path that is not plain ASCII, puts one
//! path per line whatever the path holds, and reports a moved file under its
//! new path alone. A list read that way names files that do not exist and
//! leaves out files that changed. The commands live here so that a caller
//! cannot forget the options that prevent it.

use std::ffi::OsStr;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The paths `git diff <args>` finds changed, a moved file under both its old
/// and its new path. `git` is the command up to the subcommand.
pub(crate) fn changed<A: AsRef<OsStr>>(
    mut git: Command,
    args: impl IntoIterator<Item = A>,
) -> anyhow::Result<Vec<PathBuf>> {
    git.args(["diff", "--name-only", "--no-renames", "-z"]);
    read(git.args(args))
}

/// The paths `git ls-files <args>` lists. `git` is the command up to the
/// subcommand.
pub(crate) fn listed<A: AsRef<OsStr>>(
    mut git: Command,
    args: impl IntoIterator<Item = A>,
) -> anyhow::Result<Vec<PathBuf>> {
    git.args(["ls-files", "-z"]);
    read(git.args(args))
}

fn read(git: &mut Command) -> anyhow::Result<Vec<PathBuf>> {
    let out = git.output()?;
    anyhow::ensure!(
        out.status.success(),
        "git could not list paths: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    split(&out.stdout)
}

/// Split what a git command printed under `-z`, for the one that needs other
/// options than the two above.
///
/// On Unix a path is bytes and none is refused. Elsewhere a path that is not
/// UTF-8 has no exact form, so it is refused by its name.
pub(crate) fn split(listing: &[u8]) -> anyhow::Result<Vec<PathBuf>> {
    listing
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(|path| {
            #[cfg(unix)]
            let path = OsStr::from_bytes(path);
            #[cfg(not(unix))]
            let path = std::str::from_utf8(path).map_err(|_| not_utf8(path))?;
            Ok(PathBuf::from(path))
        })
        .collect()
}

/// The paths as text, for a comparison with paths that somebody wrote.
///
/// Replacing the bytes that are not UTF-8 would compare another name, so such
/// a path is refused by its name.
pub(crate) fn text(paths: Vec<PathBuf>) -> anyhow::Result<Vec<String>> {
    paths
        .into_iter()
        .map(|path| {
            path.into_os_string()
                .into_string()
                .map_err(|path| not_utf8(path.as_encoded_bytes()))
        })
        .collect()
}

/// The path as a message shows it: as it is, or quoted and escaped when it is
/// not UTF-8. The quotes keep the escaped form from passing for a real path.
pub(crate) fn shown(path: &Path) -> String {
    path.to_str().map_or_else(
        || escaped(path.as_os_str().as_encoded_bytes()),
        str::to_owned,
    )
}

fn escaped(path: &[u8]) -> String {
    format!("\"{}\"", path.escape_ascii())
}

fn not_utf8(path: &[u8]) -> anyhow::Error {
    anyhow::anyhow!("this path is not UTF-8: {}", escaped(path))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// What a list holds is what git printed, whatever the bytes.
    #[test]
    fn a_listing_keeps_every_byte_of_a_path() {
        let listing = b"-a b.md\0two\nlines\0\"quoted\"\0 caf\xe9 \0";
        let paths = split(listing).unwrap();
        let bytes: Vec<&[u8]> = paths
            .iter()
            .map(|p| p.as_os_str().as_encoded_bytes())
            .collect();
        let expected: [&[u8]; 4] = [b"-a b.md", b"two\nlines", b"\"quoted\"", b" caf\xe9 "];
        assert_eq!(bytes, expected);
    }

    #[test]
    fn a_path_that_is_not_utf8_is_refused_as_text_and_shown_escaped() {
        let paths = split(b"plain.md\0caf\xe9.md\0").unwrap();
        assert_eq!(shown(&paths[0]), "plain.md");
        assert_eq!(shown(&paths[1]), r#""caf\xe9.md""#);
        let refusal = text(paths).unwrap_err().to_string();
        assert!(refusal.contains(r"caf\xe9.md"), "{refusal}");
    }
}
