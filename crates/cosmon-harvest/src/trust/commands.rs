// SPDX-License-Identifier: AGPL-3.0-only

//! What one repo-supplied command reaches besides the paths it spells from the
//! repository root: files named after a change of directory, files matched by a
//! pattern, and the parts nobody can resolve without running the command.
//!
//! This reads directory listings and never file contents. The caller decides
//! which of the paths found here belong to the surface (the jail, the files a
//! clone does not ship) and hashes them.

use std::path::{Path, PathBuf};

use globset::Glob;

/// Directories one command may name. Each name is tried against every earlier
/// one (`cd a && cd b`), so the work grows with the square of this number.
const MAX_DIRS: usize = 32;

/// Paths one pattern may pass through while it is expanded. Ignored files count
/// here, because git is asked about the matches only once they are known.
const MAX_PATHS: usize = 4096;

/// Options that make a tool work in the directory that follows. `-C` is
/// recognised apart, because it can share a dash with others (`make -sC dir`).
const DIR_OPTIONS: &[&str] = &["--directory", "--working-directory", "--chdir"];

/// Tools whose usual arguments name scripts kept in a file of their own
/// (`npm run build` runs a line of `package.json`).
const SCRIPT_RUNNERS: &[&str] = &[
    "npm",
    "npx",
    "pnpm",
    "yarn",
    "bun",
    "deno",
    "composer",
    "rake",
    "bundle",
    "tox",
    "nox",
    "gradle",
    "mvn",
    "ninja",
    "cmake",
    "ctest",
    "pre-commit",
];

/// Words followed by a target or a subcommand: in `just docs` and
/// `cargo test`, `docs` and `test` do not name a directory.
const TARGET_TAKERS: &[&str] = &["make", "gmake", "just", "cargo", "go", "git", "run"];

const VARIABLE: &str = "a shell variable, known only when the command runs";
const SUBSTITUTION: &str = "a command substitution, known only when the command runs";
const BRACES: &str = "braces, which are not expanded here";
const RUNNER: &str = "runs scripts from a file of its own, which is not hashed";
const DIRECTORY: &str = "a directory; the files in it are not hashed";
const PATTERN_DIRS: &str = "also matches directories; the files in them are not hashed";
const RECURSIVE: &str = "`**` is read as `*`, as `sh` does; deeper files are not hashed";
const TOO_MANY_PATHS: &str = "matches too many paths; none of them is hashed";
const TOO_MANY_DIRS: &str = "one directory too many in this command; it is not followed";
const OUTSIDE: &str = "leaves the repository; nothing there is hashed";

/// A part of a command that is not followed, and why.
type Unresolved = (String, &'static str);

/// What [`reach`] finds in one command.
pub(super) struct Reach {
    /// Paths a word may name, existing or not.
    pub(super) files: Vec<PathBuf>,
    /// Each pattern, with every path it matches.
    pub(super) patterns: Vec<(String, Vec<PathBuf>)>,
    /// What the command holds that neither list can account for.
    pub(super) unresolved: Vec<Unresolved>,
}

/// Find what `command` reaches from `root`, a canonical path.
///
/// Every word is resolved against the root and against every directory the
/// command names, wherever it names it. That is more than the shell would
/// open, and it avoids deciding which `cd` is in force at each word.
pub(super) fn reach(root: &Path, command: &str) -> Reach {
    let mut unresolved = expansions(command);
    // The default arm of a `case` is a `*` that matches no file.
    let text = if command.contains("esac") {
        command.replace("*)", ")")
    } else {
        command.to_owned()
    };
    let words: Vec<&str> = super::path_tokens(&text).collect();
    let dirs = named_dirs(root, &words, &mut unresolved);
    let followed: Vec<&str> = (0..words.len())
        .filter_map(|at| directory_operand(&words, at))
        .collect();

    let mut files = Vec::new();
    let mut patterns = Vec::new();
    for word in &words {
        for (tool, defaults) in super::IMPLICIT_DEFAULTS {
            if word == tool {
                files.extend(default_files(root, &dirs, defaults));
            }
        }
        if SCRIPT_RUNNERS.contains(word) {
            unresolved.push(((*word).to_owned(), RUNNER));
        }
        if !is_pattern(word) {
            files.extend(dirs.iter().map(|dir| dir.join(word)));
            continue;
        }
        if word.contains("**") {
            unresolved.push(((*word).to_owned(), RECURSIVE));
        }
        let expanded: Option<Vec<Vec<PathBuf>>> =
            dirs.iter().map(|dir| expand(root, dir, word)).collect();
        let Some(matches) = expanded else {
            unresolved.push(((*word).to_owned(), TOO_MANY_PATHS));
            continue;
        };
        let matches: Vec<PathBuf> = matches.into_iter().flatten().collect();
        if !followed.contains(word) && matches.iter().any(|path| path.is_dir()) {
            unresolved.push(((*word).to_owned(), PATTERN_DIRS));
        }
        patterns.push(((*word).to_owned(), matches));
    }
    for word in directory_arguments(root, &dirs, &words) {
        // `deploy/` in `deploy/{a,b}.sh` is the start of a name.
        if !followed.contains(&word) && !text.contains(&format!("{word}{{")) {
            unresolved.push((word.to_owned(), DIRECTORY));
        }
    }

    let mut seen = std::collections::HashSet::new();
    unresolved.retain(|part| seen.insert(part.clone()));
    Reach {
        files,
        patterns,
        unresolved,
    }
}

/// The files a build tool reads by itself in each of `dirs`, and in their
/// parents up to the root: `just` looks upwards for its `justfile`.
fn default_files(root: &Path, dirs: &[PathBuf], defaults: &[&str]) -> Vec<PathBuf> {
    dirs.iter()
        .flat_map(|dir| dir.ancestors().take_while(move |dir| dir.starts_with(root)))
        .flat_map(|dir| defaults.iter().map(move |name| dir.join(name)))
        .collect()
}

/// Does this word hold a shell pattern? A word with a variable in it is not
/// expanded: the variable is reported instead.
fn is_pattern(word: &str) -> bool {
    word.contains(['*', '?', '[']) && !word.contains('$') && !word.starts_with('-')
}

/// Does `path` exist inside `root` once links and `..` are resolved?
fn inside(root: &Path, path: &Path) -> bool {
    path.canonicalize()
        .is_ok_and(|canon| canon.starts_with(root))
}

/// The paths `pattern` matches from `base`, sorted, or `None` past
/// [`MAX_PATHS`]. As in `sh`, `*` stays within one path component and skips
/// hidden names. Directories outside `root` are never listed.
fn expand(root: &Path, base: &Path, pattern: &str) -> Option<Vec<PathBuf>> {
    let start = if pattern.starts_with('/') {
        Path::new("/")
    } else {
        base
    };
    let mut level = vec![start.to_path_buf()];
    for part in pattern.split('/').filter(|p| !p.is_empty() && *p != ".") {
        if !is_pattern(part) {
            level = level
                .into_iter()
                .map(|path| path.join(part))
                .filter(|path| path.exists())
                .collect();
            continue;
        }
        // `[` alone is the test command, not a pattern.
        let Ok(glob) = Glob::new(part) else {
            return Some(Vec::new());
        };
        let matcher = glob.compile_matcher();
        let mut next = Vec::new();
        for dir in level.iter().filter(|dir| inside(root, dir)) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name();
                let hidden = name.to_string_lossy().starts_with('.');
                if (hidden && !part.starts_with('.')) || name == ".git" {
                    continue;
                }
                if matcher.is_match(&name) {
                    next.push(dir.join(name));
                }
            }
            if next.len() > MAX_PATHS {
                return None;
            }
        }
        level = next;
    }
    level.sort();
    Some(level)
}

/// The directory that the word at `at` tells the command to work in.
fn directory_operand<'a>(words: &[&'a str], at: usize) -> Option<&'a str> {
    let word = *words.get(at)?;
    let operand = words
        .iter()
        .skip(at + 1)
        .copied()
        .find(|next| !next.starts_with('-'));
    let short_option = word.starts_with('-') && !word.starts_with("--");
    if matches!(word, "cd" | "pushd")
        || DIR_OPTIONS.contains(&word)
        || (short_option && word.ends_with('C'))
    {
        return operand;
    }
    if word == "just" {
        // `just deploy/install` runs `install` from the justfile of `deploy`.
        return operand?.rsplit_once('/').map(|(dir, _)| dir);
    }
    word.strip_prefix("-C")
}

/// The root, then every directory of the repository the command names.
fn named_dirs(root: &Path, words: &[&str], unresolved: &mut Vec<Unresolved>) -> Vec<PathBuf> {
    let mut dirs = vec![root.to_path_buf()];
    for at in 0..words.len() {
        let Some(name) = directory_operand(words, at) else {
            continue;
        };
        let mut found = false;
        let mut outside = name.starts_with('~');
        for base in dirs.clone() {
            for path in expand(root, &base, name).unwrap_or_default() {
                let Ok(canon) = path.canonicalize() else {
                    continue;
                };
                if !canon.is_dir() {
                    continue;
                }
                if !canon.starts_with(root) {
                    outside = true;
                    continue;
                }
                found = true;
                if dirs.contains(&canon) {
                    continue;
                }
                if dirs.len() == MAX_DIRS {
                    unresolved.push((name.to_owned(), TOO_MANY_DIRS));
                    return dirs;
                }
                dirs.push(canon);
            }
        }
        if outside && !found {
            unresolved.push((name.to_owned(), OUTSIDE));
        }
    }
    dirs
}

/// The words that name a directory of the repository (`run-parts hooks.d`,
/// `pytest tests`): the command may run any file in it.
fn directory_arguments<'a>(root: &Path, dirs: &[PathBuf], words: &[&'a str]) -> Vec<&'a str> {
    let mut found = Vec::new();
    let mut previous = "";
    for (at, &word) in words.iter().enumerate() {
        let target = TARGET_TAKERS.contains(&previous) && !word.contains('/');
        previous = word;
        // `. ./env.sh` reads a file, which is hashed.
        let sources = word == "."
            && words
                .get(at + 1)
                .is_some_and(|next| dirs.iter().any(|dir| dir.join(next).is_file()));
        if target || sources || is_pattern(word) {
            continue;
        }
        if dirs
            .iter()
            .map(|dir| dir.join(word))
            .any(|path| path.is_dir() && inside(root, &path))
        {
            found.push(word);
        }
    }
    found
}

/// The variables, substitutions and braces of `command`. Read from the text
/// itself, because splitting it into words loses the delimiters.
fn expansions(command: &str) -> Vec<Unresolved> {
    let words: Vec<&str> = super::path_tokens(command).collect();
    let loop_variables: Vec<&str> = words
        .windows(3)
        .filter(|w| w[0] == "for" && w[2] == "in")
        .map(|w| w[1])
        .collect();
    let mut found = Vec::new();
    let mut resume = 0;
    for (at, c) in command.char_indices() {
        if at < resume {
            continue;
        }
        let rest = &command[at..];
        let expansion = match c {
            '`' => rest[1..].find('`').map(|end| (end + 2, SUBSTITUTION)),
            '$' => dollar(rest),
            '{' => braces(rest),
            _ => None,
        };
        let Some((len, reason)) = expansion else {
            continue;
        };
        resume = at + len;
        let part = &rest[..len];
        // The words a `for` loop runs over are read where they are written, so
        // its variable adds nothing, unless it is only a piece of a name.
        let alone = command[..at].chars().next_back().is_none_or(ends_word)
            && command[resume..].chars().next().is_none_or(ends_word);
        if alone && loop_variables.contains(&part.trim_matches(['$', '{', '}'])) {
            continue;
        }
        found.push((part.to_owned(), reason));
    }
    found
}

/// Can `c` stand next to a word without being part of it?
fn ends_word(c: char) -> bool {
    c.is_whitespace() || matches!(c, '"' | '\'' | ';' | '&' | '|' | '(' | ')' | '<' | '>')
}

/// Length and kind of the expansion at the head of `rest`, which starts with
/// `$`. `$?`, `$$`, `$!` and `$#` are numbers and name no file.
fn dollar(rest: &str) -> Option<(usize, &'static str)> {
    let after = &rest[1..];
    match after.chars().next()? {
        '(' => {
            let mut depth = 0_usize;
            for (at, c) in after.char_indices() {
                match c {
                    '(' => depth += 1,
                    ')' => depth -= 1,
                    _ => {}
                }
                if depth == 0 {
                    return Some((at + 2, SUBSTITUTION));
                }
            }
            Some((rest.len(), SUBSTITUTION))
        }
        '{' => after.find('}').map(|end| (end + 2, VARIABLE)),
        '@' | '*' | '0'..='9' => Some((2, VARIABLE)),
        c if c == '_' || c.is_ascii_alphabetic() => {
            let name = after
                .find(|c: char| c != '_' && !c.is_ascii_alphanumeric())
                .unwrap_or(after.len());
            Some((name + 1, VARIABLE))
        }
        _ => None,
    }
}

/// Length of `{a,b}`, `{1..3}` or a `{placeholder}` at the head of `rest`,
/// which starts with `{`. A `{ group; }` and the `{}` of `find` are neither.
fn braces(rest: &str) -> Option<(usize, &'static str)> {
    let end = rest.find('}')?;
    let inner = &rest[1..end];
    let list = inner.contains(',') || inner.contains("..");
    let name = inner
        .chars()
        .all(|c| c == '_' || c == '-' || c.is_ascii_alphanumeric());
    let expands = !inner.is_empty() && !inner.contains(char::is_whitespace) && (list || name);
    expands.then_some((end + 1, BRACES))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The parts reported for `command` in a repository holding `deploy/`,
    /// `docs/` and `env.sh`.
    fn parts(command: &str) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("deploy/eu")).unwrap();
        std::fs::create_dir(root.join("docs")).unwrap();
        std::fs::write(root.join("env.sh"), "").unwrap();
        std::fs::write(root.join("deploy/run.sh"), "").unwrap();
        reach(&root, command)
            .unresolved
            .into_iter()
            .map(|(part, _)| part)
            .collect()
    }

    #[test]
    fn commands_that_are_followed_report_nothing() {
        for command in [
            "cd deploy && sh ./run.sh",
            "make -sC deploy all",
            "cd deploy/*/ && sh ./run.sh",
            "for f in deploy/r*.sh; do sh \"$f\"; done",
            "for f in deploy/r*.sh; do sh ${f}; done",
            "just docs && cargo test",
            ". ./env.sh",
            "[ -f env.sh ] && sh env.sh; echo $?",
            "find env.sh -exec sh {} +",
            "case x in *) sh env.sh;; esac",
        ] {
            assert_eq!(parts(command), Vec::<String>::new(), "`{command}`");
        }
    }

    #[test]
    fn what_cannot_be_followed_is_reported() {
        for (command, part) in [
            ("sh $SCRIPT", "$SCRIPT"),
            ("sh ${DIR}/run.sh", "${DIR}"),
            ("for f in run; do sh deploy/$f.sh; done", "$f"),
            ("sh $(cat (name))", "$(cat (name))"),
            ("sh `cat name`", "`cat name`"),
            ("sh deploy/{a,b}.sh", "{a,b}"),
            ("sh deploy/{slug}.sh", "{slug}"),
            ("npm run build", "npm"),
            ("run-parts deploy", "deploy"),
            ("sh deploy/*", "deploy/*"),
            ("cat deploy/**/*.sh", "deploy/**/*.sh"),
            ("cd .. && sh x.sh", ".."),
        ] {
            assert_eq!(parts(command), [part], "`{command}`");
        }
    }
}
