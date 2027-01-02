// SPDX-License-Identifier: AGPL-3.0-only

//! The files git ignores in a worktree that is about to be removed.
//!
//! `git status` does not list them and `git worktree remove` deletes them, so
//! a result a worker left under an ignored directory used to disappear with
//! the worktree. They are now copied to the molecule's directory first, except
//! what [`is_rebuildable`] recognizes. When a copy is not possible the caller
//! keeps the worktree.
//!
//! The copies go to `rescued-ignored/<n>/<path in the worktree>`. `n` is 1,
//! and grows only when a path already holds something else, from an earlier
//! `cs done` of the same molecule: no copy is ever overwritten.

use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::git_paths;

/// The most bytes copied for one molecule. A forgotten dataset or model must
/// not fill the disk that holds the state of the whole galaxy; the results,
/// logs and notes this is for are far smaller.
const MAX_BYTES: u64 = 200 * 1024 * 1024;

/// The most files copied for one molecule. Tools that walk the state directory
/// read every entry of it, and that many small files are an unpacked archive
/// or a cache without a tag more often than results.
const MAX_FILES: usize = 10_000;

/// The directory of the molecule that receives the copies.
const DIRECTORY: &str = "rescued-ignored";

/// What makes git ignore [`DIRECTORY`] wherever it is. A rule copied with the
/// files cannot undo it: git does not look for rules under an ignored
/// directory, and every copy is one directory below.
const IGNORE_EVERYTHING: &str = "*\n";

/// The prefix of the directories that hold a copy until it is complete.
const PARTIAL: &str = "partial-";

/// How a `CACHEDIR.TAG` starts when it is one (<https://bford.info/cachedir/>).
const CACHE_TAG: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";

/// What [`is_rebuildable`] needs to know of an ignored entry.
#[derive(Debug, Clone, Copy)]
enum Entry<'a> {
    File,
    Link,
    Directory {
        /// The start of its `CACHEDIR.TAG`, empty without one.
        tag: &'a [u8],
        has_pyvenv_cfg: bool,
    },
}

/// Whether the ignored entry at `path`, relative to the worktree, can be
/// rebuilt, with everything below it. In doubt it cannot: a wrong "no" costs a
/// copy, a wrong "yes" loses the only one.
///
/// - `CACHEDIR.TAG` with its signature: the tool that fills the directory
///   declares that it is a cache. Cargo, pytest, ruff and mypy do.
/// - `pyvenv.cfg`: a Python environment, made again from its requirements.
/// - `target` at the root of the worktree: the derived root that
///   `cs purge --worktrees` reclaims. Deeper, the name proves nothing, and a
///   build directory of Cargo has its tag there.
/// - `node_modules`: made again from the lock file by the package manager.
/// - `__pycache__` and `*.pyc`: compiled from the sources by Python.
///
/// `build/`, `dist/`, `site/`, `.env` and what LaTeX leaves are not here: the
/// name alone does not prove that they can be rebuilt. A link is never
/// rebuildable, because copying it costs nothing.
fn is_rebuildable(path: &Path, entry: Entry<'_>) -> bool {
    match entry {
        Entry::File => path.extension() == Some(OsStr::new("pyc")),
        Entry::Link => false,
        Entry::Directory {
            tag,
            has_pyvenv_cfg,
        } => {
            tag.starts_with(CACHE_TAG)
                || has_pyvenv_cfg
                || path == Path::new("target")
                || path.file_name() == Some(OsStr::new("node_modules"))
                || path.file_name() == Some(OsStr::new("__pycache__"))
        }
    }
}

/// How much one entry of git's list, or all of them, would take to copy.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Extent {
    bytes: u64,
    files: usize,
}

/// The ignored files of one worktree, as they were when it was surveyed.
#[derive(Debug, Default)]
pub(crate) struct IgnoredFiles {
    /// Files and links to copy, relative to the worktree. Holds no more than
    /// one past [`MAX_FILES`]; `total` counts them all.
    to_copy: Vec<PathBuf>,
    total: Extent,
    /// What each entry of git's list amounts to, rebuildable content apart.
    listed: Vec<(PathBuf, Extent)>,
    rebuildable: Vec<PathBuf>,
    /// Repositories and worktrees among them, outermost only.
    repositories: Vec<PathBuf>,
}

impl IgnoredFiles {
    /// Read what git ignores in `worktree`. Changes nothing.
    ///
    /// # Errors
    /// When git or the file system does not answer for all of it. That is not
    /// an empty list: the caller must keep the worktree.
    pub(crate) fn survey(worktree: &Path) -> anyhow::Result<Self> {
        ensure_own_top_level(worktree)?;
        // With `--directory` git does not walk a directory that is ignored as
        // a whole. It may list such a directory and then some of its content.
        let mut listing = git_paths::listed(
            git(worktree),
            ["--others", "--ignored", "--exclude-standard", "--directory"],
        )?;
        listing.sort();
        let mut found = Self::default();
        let mut covered: Option<PathBuf> = None;
        for path in listing {
            if covered.as_ref().is_some_and(|dir| path.starts_with(dir)) {
                continue;
            }
            // Git ends a directory with a slash, which makes a file system
            // call follow a link.
            let path: PathBuf = path.components().collect();
            if let Some(cache) = rebuildable_parent(worktree, &path) {
                found.rebuildable.push(cache.clone());
                covered = Some(cache);
                continue;
            }
            let before = found.total;
            found.visit(worktree, &path)?;
            let extent = Extent {
                bytes: found.total.bytes - before.bytes,
                files: found.total.files - before.files,
            };
            if extent.files > 0 {
                found.listed.push((path.clone(), extent));
            }
            covered = Some(path);
        }
        Ok(found)
    }

    fn visit(&mut self, worktree: &Path, path: &Path) -> anyhow::Result<()> {
        let at = worktree.join(path);
        let read = |e: io::Error| anyhow::anyhow!("{}: {e}", git_paths::shown(path));
        let meta = fs::symlink_metadata(&at).map_err(read)?;
        if meta.is_dir() {
            if is_rebuildable_directory(worktree, path) {
                self.rebuildable.push(path.to_owned());
                return Ok(());
            }
            let mut names = fs::read_dir(&at)
                .and_then(|entries| {
                    entries
                        .map(|entry| entry.map(|entry| entry.file_name()))
                        .collect::<io::Result<Vec<_>>>()
                })
                .map_err(read)?;
            names.sort();
            let in_worktrees = path.parent().and_then(Path::file_name);
            let is_repository = names.iter().any(|name| name == ".git")
                || (in_worktrees == Some(OsStr::new(".worktrees")) && !names.is_empty());
            let outer = self.repositories.last();
            if is_repository && !outer.is_some_and(|outer| path.starts_with(outer)) {
                self.repositories.push(path.to_owned());
            }
            for name in names {
                self.visit(worktree, &path.join(name))?;
            }
            return Ok(());
        }
        let entry = if meta.is_symlink() {
            Entry::Link
        } else if meta.is_file() {
            Entry::File
        } else {
            // A socket or a pipe holds nothing once its process is gone.
            return Ok(());
        };
        if is_rebuildable(path, entry) {
            self.rebuildable.push(path.to_owned());
            return Ok(());
        }
        self.total.bytes += meta.len();
        self.total.files += 1;
        if self.to_copy.len() <= MAX_FILES {
            self.to_copy.push(path.to_owned());
        }
        Ok(())
    }

    /// Whether removing the worktree loses no ignored file.
    pub(crate) fn is_empty(&self) -> bool {
        self.total.files == 0 && self.repositories.is_empty()
    }

    /// Their number and size, for a message.
    pub(crate) fn extent(&self) -> String {
        format!(
            "{} ignored file(s), {}",
            self.total.files,
            human_size(self.total.bytes)
        )
    }

    /// Why they are not copied, or `None` when they can be.
    pub(crate) fn refusal(&self) -> Option<String> {
        if !self.repositories.is_empty() {
            return Some(format!(
                "a git repository or worktree is never copied: {}",
                first_of(self.repositories.iter().map(|path| one_line(path)))
            ));
        }
        (self.total.bytes > MAX_BYTES || self.total.files > MAX_FILES).then(|| {
            format!(
                "the limit is {} and {MAX_FILES} files",
                human_size(MAX_BYTES)
            )
        })
    }

    /// The entries of git's list that take the most, for a message.
    pub(crate) fn largest(&self) -> String {
        let mut listed: Vec<_> = self.listed.iter().collect();
        listed.sort_by_key(|(_, extent)| std::cmp::Reverse(*extent));
        first_of(listed.into_iter().map(|(path, extent)| {
            format!(
                "{} ({}, {} file(s))",
                one_line(path),
                human_size(extent.bytes),
                extent.files
            )
        }))
    }

    /// One line that names what is not copied because it can be rebuilt.
    pub(crate) fn rebuildable_note(&self) -> Option<String> {
        (!self.rebuildable.is_empty()).then(|| {
            format!(
                "not copied, rebuildable: {}",
                first_of(self.rebuildable.iter().map(|path| one_line(path)))
            )
        })
    }

    /// Where [`copy_to`](Self::copy_to) puts the files of a molecule.
    pub(crate) fn destination(molecule_dir: &Path) -> PathBuf {
        molecule_dir.join(DIRECTORY)
    }

    /// Copy the files under [`destination`](Self::destination). A file already
    /// there with the same type, mode and content is not copied again.
    ///
    /// # Errors
    /// At the first file that could not be copied, named. What was copied
    /// before it is complete and stays for the next run.
    pub(crate) fn copy_to(&self, worktree: &Path, molecule_dir: &Path) -> anyhow::Result<()> {
        if self.to_copy.is_empty() {
            return Ok(());
        }
        let root = Self::destination(molecule_dir);
        prepare(&root).map_err(|e| anyhow::anyhow!("{}: {e}", root.display()))?;
        let partial = tempfile::Builder::new().prefix(PARTIAL).tempdir_in(&root)?;
        for path in &self.to_copy {
            copy_one(worktree, path, &root, &partial.path().join("file"))
                .map_err(|e| anyhow::anyhow!("{}: {e}", git_paths::shown(path)))?;
        }
        Ok(())
    }
}

fn git(worktree: &Path) -> Command {
    let mut git = Command::new("git");
    git.env("LC_ALL", "C").arg("-C").arg(worktree);
    git
}

/// Git answers for the repository around a directory it does not know, and
/// that answer says nothing about the directory.
fn ensure_own_top_level(worktree: &Path) -> anyhow::Result<()> {
    let out = git(worktree)
        .args(["rev-parse", "--show-prefix"])
        .output()?;
    anyhow::ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    anyhow::ensure!(
        out.stdout.iter().all(u8::is_ascii_whitespace),
        "git does not know this directory as a worktree"
    );
    Ok(())
}

/// The outermost directory above `path` that can be rebuilt. Git lists the
/// content of a cache that is ignored by a file inside it.
fn rebuildable_parent(worktree: &Path, path: &Path) -> Option<PathBuf> {
    let mut parents: Vec<&Path> = path.ancestors().skip(1).collect();
    // The last one is the worktree itself, which is no cache whatever it holds.
    parents.pop();
    parents.reverse();
    parents
        .into_iter()
        .find(|parent| is_rebuildable_directory(worktree, parent))
        .map(Path::to_owned)
}

/// [`is_rebuildable`] for a directory, with what it asks read from the disk.
fn is_rebuildable_directory(worktree: &Path, path: &Path) -> bool {
    let at = worktree.join(path);
    let tag = start_of_cache_tag(&at);
    let has_pyvenv_cfg = is_regular_file(&at.join("pyvenv.cfg"));
    is_rebuildable(
        path,
        Entry::Directory {
            tag: &tag,
            has_pyvenv_cfg,
        },
    )
}

fn is_regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file())
}

/// The start of the directory's `CACHEDIR.TAG`. Empty when there is none or it
/// cannot be read: the directory is then not taken for a cache.
fn start_of_cache_tag(directory: &Path) -> Vec<u8> {
    let tag = directory.join("CACHEDIR.TAG");
    let mut start = vec![0; CACHE_TAG.len()];
    let read = is_regular_file(&tag)
        && fs::File::open(tag).is_ok_and(|mut file| file.read_exact(&mut start).is_ok());
    if read {
        start
    } else {
        Vec::new()
    }
}

/// Make `root` ready: ignored by git before anything is in it, and without
/// what a killed run left half copied.
fn prepare(root: &Path) -> io::Result<()> {
    fs::create_dir_all(root)?;
    if !fs::symlink_metadata(root)?.is_dir() {
        return Err(io::Error::other("is a link, not a directory"));
    }
    let rules = root.join(".gitignore");
    // Written once: a rewrite would leave it empty for a moment.
    if fs::read(&rules).ok().as_deref() != Some(IGNORE_EVERYTHING.as_bytes()) {
        fs::write(&rules, IGNORE_EVERYTHING)?;
    }
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if entry
            .file_name()
            .as_encoded_bytes()
            .starts_with(PARTIAL.as_bytes())
        {
            fs::remove_dir_all(entry.path())?;
        }
    }
    Ok(())
}

/// What is at the place of a copy.
enum Place {
    Free,
    Same,
    Taken,
}

/// Copy `worktree/path` to the first `root/<n>/path` that is free, unless an
/// earlier one holds the same. `partial` is where the copy is made: a file
/// gets its name only once it is complete.
fn copy_one(worktree: &Path, path: &Path, root: &Path, partial: &Path) -> io::Result<()> {
    let from = worktree.join(path);
    let meta = fs::symlink_metadata(&from)?;
    let mut run = 1_u32;
    let directory = loop {
        let directory = root.join(run.to_string());
        match place(&from, &meta, &directory, path)? {
            Place::Same => return Ok(()),
            Place::Free => break directory,
            Place::Taken => run += 1,
        }
    };
    make_parents(worktree, path, &directory)?;
    let to = directory.join(path);
    if meta.is_symlink() {
        return make_link(&fs::read_link(&from)?, &to);
    }
    if !meta.is_file() {
        return Err(io::Error::other("is no longer a file"));
    }
    fs::copy(&from, partial)?;
    fs::set_permissions(partial, meta.permissions())?;
    fs::rename(partial, to)
}

/// Look at `directory/path` without following a link on the way: a link that
/// was copied earlier may lead out of the directory.
fn place(from: &Path, meta: &fs::Metadata, directory: &Path, path: &Path) -> io::Result<Place> {
    let mut at = directory.to_owned();
    for part in path.components() {
        match fs::symlink_metadata(&at) {
            Ok(parent) if parent.is_dir() => at.push(part),
            Ok(_) => return Ok(Place::Taken),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Place::Free),
            Err(e) => return Err(e),
        }
    }
    match fs::symlink_metadata(&at) {
        Ok(there) if is_same(from, meta, &at, &there)? => Ok(Place::Same),
        Ok(_) => Ok(Place::Taken),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Place::Free),
        Err(e) => Err(e),
    }
}

fn is_same(a: &Path, meta_a: &fs::Metadata, b: &Path, meta_b: &fs::Metadata) -> io::Result<bool> {
    if meta_a.is_symlink() && meta_b.is_symlink() {
        return Ok(fs::read_link(a)? == fs::read_link(b)?);
    }
    if !(meta_a.is_file() && meta_b.is_file())
        || meta_a.len() != meta_b.len()
        || meta_a.permissions() != meta_b.permissions()
    {
        return Ok(false);
    }
    // Both fit in memory: nothing larger than MAX_BYTES is ever copied.
    Ok(fs::read(a)? == fs::read(b)?)
}

/// Make the directories above `directory/path`, each with the mode it has in
/// the worktree. The owner can always write to them, or the next file could
/// not be added.
fn make_parents(worktree: &Path, path: &Path, directory: &Path) -> io::Result<()> {
    fs::create_dir_all(directory)?;
    let mut parents: Vec<&Path> = path.ancestors().skip(1).collect();
    parents.pop();
    for parent in parents.into_iter().rev() {
        match fs::create_dir(directory.join(parent)) {
            Ok(()) => copy_directory_mode(&worktree.join(parent), &directory.join(parent))?,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(unix)]
fn copy_directory_mode(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let mode = fs::metadata(from)?.permissions().mode();
    fs::set_permissions(to, fs::Permissions::from_mode(mode | 0o700))
}

#[cfg(not(unix))]
fn copy_directory_mode(_from: &Path, _to: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn make_link(target: &Path, at: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, at)
}

#[cfg(not(unix))]
fn make_link(_target: &Path, _at: &Path) -> io::Result<()> {
    Err(io::Error::other("a link cannot be copied on this platform"))
}

/// The first few of `names`, and how many more there are.
fn first_of(names: impl ExactSizeIterator<Item = String>) -> String {
    const SHOWN: usize = 3;
    let more = names.len().saturating_sub(SHOWN);
    let shown = names.take(SHOWN).collect::<Vec<_>>().join(", ");
    if more == 0 {
        shown
    } else {
        format!("{shown} and {more} more")
    }
}

/// The path as a message shows it, on one line whatever it holds.
fn one_line(path: &Path) -> String {
    let shown = git_paths::shown(path);
    if shown.contains(char::is_control) {
        format!("{shown:?}")
    } else {
        shown
    }
}

fn human_size(bytes: u64) -> String {
    const UNITS: [(u64, &str); 3] = [(1 << 30, "GiB"), (1 << 20, "MiB"), (1 << 10, "KiB")];
    UNITS.iter().find(|(unit, _)| bytes >= *unit).map_or_else(
        || format!("{bytes} B"),
        |(unit, name)| format!("{}.{} {name}", bytes / unit, bytes % unit * 10 / unit),
    )
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt as _};

    const PLAIN: Entry<'_> = Entry::Directory {
        tag: b"",
        has_pyvenv_cfg: false,
    };

    fn tagged(tag: &[u8]) -> Entry<'_> {
        Entry::Directory {
            tag,
            has_pyvenv_cfg: false,
        }
    }

    #[test]
    fn caches_environments_and_compiled_python_can_be_rebuilt() {
        let environment = Entry::Directory {
            tag: b"",
            has_pyvenv_cfg: true,
        };
        for (path, entry) in [
            ("any/name", tagged(CACHE_TAG)),
            ("any/name", environment),
            ("target", PLAIN),
            ("web/node_modules", PLAIN),
            ("src/__pycache__", PLAIN),
            ("src/mod.pyc", Entry::File),
        ] {
            assert!(is_rebuildable(Path::new(path), entry), "{path} {entry:?}");
        }
    }

    #[test]
    fn what_is_in_doubt_cannot_be_rebuilt() {
        for (path, entry) in [
            ("build", PLAIN),
            ("dist", PLAIN),
            ("site", PLAIN),
            ("results", PLAIN),
            ("data/target", PLAIN),
            (".venv", PLAIN),
            ("cache", tagged(b"Signature: not the one")),
            (
                "cache",
                tagged(b" Signature: 8a477f597d28d172789f06886806bc55"),
            ),
            ("old.pyc", PLAIN),
            (".env", Entry::File),
            ("paper.aux", Entry::File),
            ("target", Entry::File),
            ("node_modules", Entry::File),
            ("target", Entry::Link),
            ("mod.pyc", Entry::Link),
        ] {
            assert!(!is_rebuildable(Path::new(path), entry), "{path} {entry:?}");
        }
    }

    fn of_extent(bytes: u64, files: usize) -> IgnoredFiles {
        IgnoredFiles {
            total: Extent { bytes, files },
            ..IgnoredFiles::default()
        }
    }

    #[test]
    fn the_limits_themselves_are_still_copied() {
        assert_eq!(of_extent(MAX_BYTES, MAX_FILES).refusal(), None);
        assert!(of_extent(MAX_BYTES + 1, 1).refusal().is_some());
        assert!(of_extent(1, MAX_FILES + 1).refusal().is_some());
    }

    #[test]
    fn a_message_names_the_largest_entries_on_one_line() {
        let entry = |path: &str, bytes| (PathBuf::from(path), Extent { bytes, files: 1 });
        let found = IgnoredFiles {
            listed: vec![
                entry("small", 1),
                entry("a\nb", 3 << 20),
                entry("half", 1536),
                entry("none", 0),
                entry("big", 5 << 30),
            ],
            ..IgnoredFiles::default()
        };
        assert_eq!(
            found.largest(),
            "big (5.0 GiB, 1 file(s)), \"a\\nb\" (3.0 MiB, 1 file(s)), \
             half (1.5 KiB, 1 file(s)) and 2 more"
        );
    }

    /// A worktree and a molecule directory, side by side.
    fn two_directories() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let worktree = tmp.path().join("worktree");
        let molecule = tmp.path().join("molecule");
        fs::create_dir(&worktree).unwrap();
        fs::create_dir(&molecule).unwrap();
        (tmp, worktree, molecule)
    }

    fn copying(paths: &[&str]) -> IgnoredFiles {
        IgnoredFiles {
            to_copy: paths.iter().map(PathBuf::from).collect(),
            ..IgnoredFiles::default()
        }
    }

    /// The first run copied a link. A directory has its name in the second:
    /// a file below it must not be written through the link.
    #[test]
    fn a_copy_does_not_go_through_a_link_copied_earlier() {
        let (tmp, worktree, molecule) = two_directories();
        let outside = tmp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        symlink(&outside, worktree.join("results")).unwrap();
        copying(&["results"]).copy_to(&worktree, &molecule).unwrap();

        fs::remove_file(worktree.join("results")).unwrap();
        fs::create_dir(worktree.join("results")).unwrap();
        fs::write(worktree.join("results/run1.csv"), "a").unwrap();
        copying(&["results/run1.csv"])
            .copy_to(&worktree, &molecule)
            .unwrap();

        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
        let kept = IgnoredFiles::destination(&molecule);
        assert_eq!(fs::read_link(kept.join("1/results")).unwrap(), outside);
        assert_eq!(fs::read(kept.join("2/results/run1.csv")).unwrap(), b"a");
    }

    /// A directory only its owner could enter does not become public, and one
    /// its owner could not write to still receives its files.
    #[test]
    fn a_directory_keeps_its_mode_and_stays_writable_by_its_owner() {
        let (_tmp, worktree, molecule) = two_directories();
        let set = |dir: &str, mode| {
            fs::set_permissions(worktree.join(dir), fs::Permissions::from_mode(mode)).unwrap();
        };
        for dir in ["private", "fixed"] {
            fs::create_dir(worktree.join(dir)).unwrap();
            fs::write(worktree.join(dir).join("a"), "a").unwrap();
            fs::write(worktree.join(dir).join("b"), "b").unwrap();
        }
        set("private", 0o700);
        set("fixed", 0o550);
        let copied = copying(&["fixed/a", "fixed/b", "private/a", "private/b"])
            .copy_to(&worktree, &molecule);
        set("fixed", 0o750);
        copied.unwrap();

        let mode = |dir: &str| {
            let copy = IgnoredFiles::destination(&molecule).join("1").join(dir);
            assert_eq!(fs::read_dir(&copy).unwrap().count(), 2);
            fs::metadata(copy).unwrap().permissions().mode() & 0o777
        };
        assert_eq!(mode("private"), 0o700);
        assert_eq!(mode("fixed"), 0o750);
    }
}
