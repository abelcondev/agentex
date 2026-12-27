//! The shell commands the user confirms every time in every mode but Full
//! access, which never asks: the ones that destroy work that can't be
//! recovered. One list for every engine (agentex's own loop, Claude Code,
//! Codex, Antigravity); see [`check`].
//!
//! - `rm -r`, `rmdir` and `find -delete` / `-exec rm -r` on anything but
//!   throwaway paths: inside the session's folder, under a build or cache dir
//!   ([`DISPOSABLE`]); elsewhere, inside a temp dir (`/tmp`, `$TMPDIR`);
//! - `git push` that forces, deletes or mirrors, unless it only touches the
//!   session's own branch; `git reset --hard`; `git clean -f`;
//!   `git checkout -- .` / `git restore .` over uncommitted changes;
//!   `git branch -D` of another branch; `git worktree remove` of another
//!   worktree;
//! - `DROP`/`TRUNCATE`/`DELETE` without `WHERE` sent to a database client,
//!   `dropdb`, `docker volume rm|prune`, `docker system prune`;
//! - `gh repo delete`, `gh release delete`.
//!
//! Inside an isolated linked worktree (not the main checkout, not outside git,
//! and not on a shared branch such as `main`, `master`, `develop`, `trunk`, or
//! `origin/HEAD`), discards and deletes strictly contained within that same
//! worktree do not ask: `git checkout -- …`/`-f`, `git restore …`,
//! `git clean -f …`, `git reset --hard …` targeting that worktree, and `rm -r`,
//! `rmdir`, `find -delete` / `-exec rm -r` whose paths all resolve strictly
//! inside that worktree's root (never the root itself, nor escaping via `..`,
//! symlinks, variables, or ambiguous globs). The main checkout, non-git
//! folders, commands targeting another repo/worktree (e.g. via `git -C` or
//! `cd`), and shared/external resources keep full confirmation.
//!
//! It errs toward asking: a path it can't resolve (`$VAR`, `*`, read from
//! stdin) is not a throwaway one.

use std::path::{Component, Path, PathBuf};
use std::process::Command;

/// Folders whose contents are rebuilt or re-downloaded: deleting under them
/// (inside the session's folder) is never asked about.
pub const DISPOSABLE: [&str; 14] = [
    "target",
    "node_modules",
    "dist",
    "build",
    ".cache",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".next",
    ".turbo",
    ".parcel-cache",
    "coverage",
    ".gradle",
];

/// Programs that send SQL to a database.
const DB_CLIENTS: [&str; 9] = [
    "psql",
    "mysql",
    "mariadb",
    "sqlite3",
    "sqlcmd",
    "duckdb",
    "clickhouse-client",
    "cockroach",
    "pgcli",
];

/// Branches that are never a session's own, even when checked out.
const SHARED_BRANCHES: [&str; 4] = ["main", "master", "develop", "trunk"];

/// Why `cmd`, run in `cwd`, destroys work that can't be recovered; `None`
/// when it doesn't.
pub fn check(cmd: &str, cwd: &Path) -> Option<String> {
    let session = Session::new(cwd);
    eval_parts(cmd, &session, &session, 0)
}

/// Evaluates `cmd` part-by-part, tracking `cd`/`pushd`/`popd` so a directory
/// change that leaves the original linked worktree (or moves somewhere
/// unresolvable) does not keep the linked-worktree relaxation.
fn eval_parts(cmd: &str, s: &Session, origin: &Session, depth: u8) -> Option<String> {
    if let Some(reason) = sql(cmd) {
        return Some(reason);
    }
    let mut cwd_override: Option<PathBuf> = None;
    let mut cwd_unknown = !s.trusted_cwd;
    for words in parts(cmd) {
        let unwrapped = unwrap(&words);
        if let Some(program) = unwrapped.first().map(String::as_str) {
            match program {
                "cd" | "pushd" => {
                    let cur_cwd = cwd_override.as_deref().unwrap_or(s.cwd);
                    match cd_target(&unwrapped[1..], cur_cwd) {
                        Some(next) if !cwd_unknown => cwd_override = Some(next),
                        _ => cwd_unknown = true,
                    }
                    continue;
                }
                "popd" => {
                    cwd_unknown = true;
                    continue;
                }
                _ => {}
            }
        }
        let shifted;
        let current = if cwd_unknown {
            shifted = Session::new_untrusted(s.cwd);
            &shifted
        } else if let Some(ref dir) = cwd_override {
            shifted = Session::new(dir);
            &shifted
        } else {
            s
        };
        if let Some(reason) = part(&unwrapped, current, origin, depth) {
            return Some(reason);
        }
    }
    None
}

/// Resolves the target directory of a `cd`/`pushd` command, or `None` when it
/// cannot be determined (e.g. `cd -`, variables, globs, dangling symlinks).
fn cd_target(args: &[String], cwd: &Path) -> Option<PathBuf> {
    let mut target: Option<&str> = None;
    let mut after_sep = false;
    for a in args {
        if after_sep {
            target = Some(a.as_str());
            break;
        }
        match a.as_str() {
            "--" => after_sep = true,
            "-L" | "-P" | "-e" | "-@" => {}
            "-" => return None,
            a if a.starts_with('-') => return None,
            a => {
                target = Some(a);
                break;
            }
        }
    }
    let raw = target.unwrap_or("~");
    if raw.contains(['*', '?', '[']) {
        return None;
    }
    resolve_on_disk(raw, cwd)
}

/// What a check needs to know about the session, looked up only when needed.
struct Session<'a> {
    cwd: &'a Path,
    trusted_cwd: bool,
    branch: std::cell::OnceCell<Option<String>>,
    root: std::cell::OnceCell<Option<PathBuf>>,
    linked_worktree: std::cell::OnceCell<bool>,
}

impl<'a> Session<'a> {
    fn new(cwd: &'a Path) -> Self {
        Self {
            cwd,
            trusted_cwd: true,
            branch: Default::default(),
            root: Default::default(),
            linked_worktree: Default::default(),
        }
    }

    fn new_untrusted(cwd: &'a Path) -> Self {
        Self {
            cwd,
            trusted_cwd: false,
            branch: Default::default(),
            root: Default::default(),
            linked_worktree: Default::default(),
        }
    }

    /// The branch checked out in the session's folder, unless it is one
    /// that is shared (`main`, the remote's default).
    fn own_branch(&self) -> Option<&str> {
        self.branch
            .get_or_init(|| {
                let b = git(self.cwd, &["symbolic-ref", "--quiet", "--short", "HEAD"])?;
                let default = git(
                    self.cwd,
                    &[
                        "symbolic-ref",
                        "--quiet",
                        "--short",
                        "refs/remotes/origin/HEAD",
                    ],
                );
                let default = default.as_deref().and_then(|d| d.split_once('/'));
                let shared =
                    SHARED_BRANCHES.contains(&b.as_str()) || default.is_some_and(|(_, d)| d == b);
                (!shared).then_some(b)
            })
            .as_deref()
    }

    /// The top of the session's working tree.
    fn root(&self) -> Option<&Path> {
        self.root
            .get_or_init(|| git(self.cwd, &["rev-parse", "--show-toplevel"]).map(PathBuf::from))
            .as_deref()
    }

    /// Whether `cwd` is inside a linked git worktree (not the main checkout,
    /// not a bare repository, not a submodule, and not outside git).
    fn is_linked_worktree(&self) -> bool {
        *self.linked_worktree.get_or_init(|| {
            let Some(out) = git(
                self.cwd,
                &[
                    "rev-parse",
                    "--path-format=absolute",
                    "--is-inside-work-tree",
                    "--git-dir",
                    "--git-common-dir",
                ],
            ) else {
                return false;
            };
            let mut lines = out.lines();
            let inside = lines.next() == Some("true");
            let git_dir = lines.next();
            let common_dir = lines.next();
            inside && git_dir.is_some() && common_dir.is_some() && git_dir != common_dir
        })
    }

    /// Whether this session is in a linked worktree on its own (non-shared)
    /// branch with a known working directory.
    fn isolated_worktree(&self) -> bool {
        self.trusted_cwd && self.is_linked_worktree() && self.own_branch().is_some()
    }

    /// Whether `raw` resolves strictly inside this session's isolated linked
    /// worktree root (matching `origin`'s worktree): not the root itself, no
    /// escapes via `..`, symlinks, variables, or ambiguous globs.
    fn inside_isolated_worktree(&self, raw: &str, origin: &Session) -> bool {
        if !self.isolated_worktree() || !same_root(self, origin) {
            return false;
        }
        let Some(root) = self.root().and_then(|r| std::fs::canonicalize(r).ok()) else {
            return false;
        };
        let Some(expanded) = expand_path(raw) else {
            return false;
        };
        let expanded_path = Path::new(&expanded);
        let has_glob = |s: &str| s.contains(['*', '?', '[']);
        // Globs in non-final components are ambiguous and could match anything.
        if expanded_path
            .parent()
            .is_some_and(|p| has_glob(&p.to_string_lossy()))
        {
            return false;
        }
        let last_glob = expanded_path
            .file_name()
            .map(|n| n.to_string_lossy())
            .filter(|n| has_glob(n));
        if let Some(ref name) = last_glob {
            // Trailing slash on a glob can dereference symlinks; leading `.`,
            // `?`, or `[` can match `.` or `..`.
            if expanded.ends_with('/') || name.starts_with(['.', '?', '[']) {
                return false;
            }
        }
        let Some(resolved) = resolve_on_disk(raw, self.cwd) else {
            return false;
        };
        if resolved == root || !resolved.starts_with(&root) {
            return false;
        }
        // Reject `rm -rf *` / `rm -rf ./*` at the worktree root itself.
        if last_glob.as_deref() == Some("*") && resolved.parent() == Some(root.as_path()) {
            return false;
        }
        true
    }

    /// Whether the working tree has uncommitted changes (or it can't tell).
    fn dirty(&self) -> bool {
        git(self.cwd, &["status", "--porcelain", "--untracked-files=no"])
            .is_none_or(|s| !s.is_empty())
    }
}

/// Whether two sessions belong to the same git working tree root.
fn same_root(a: &Session, b: &Session) -> bool {
    if std::ptr::eq(a, b) {
        return true;
    }
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    matches!((a.root(), b.root()), (Some(ra), Some(rb)) if canon(ra) == canon(rb))
}

fn git(cwd: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The simple commands of `cmd` as words, quotes removed. Loose on purpose:
/// it splits on every operator, inside `$(…)` and backticks too, and a
/// redirection ends a word, so nothing that runs is missed.
pub(crate) fn parts(cmd: &str) -> Vec<Vec<String>> {
    let mut parts = Vec::new();
    let mut words = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut chars = cmd.chars().peekable();
    let end_word = |words: &mut Vec<String>, word: &mut String, in_word: &mut bool| {
        if *in_word {
            words.push(std::mem::take(word));
            *in_word = false;
        }
    };
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_word = true;
                for ch in chars.by_ref() {
                    if ch == '\'' {
                        break;
                    }
                    word.push(ch);
                }
            }
            '"' => {
                in_word = true;
                while let Some(ch) = chars.next() {
                    match ch {
                        '"' => break,
                        '\\' => {
                            if let Some(n) = chars.next() {
                                word.push(n);
                            }
                        }
                        ch => word.push(ch),
                    }
                }
            }
            '\\' => {
                in_word = true;
                if let Some(n) = chars.next() {
                    word.push(n);
                }
            }
            ';' | '\n' | '|' | '&' | '(' | ')' | '`' | '{' | '}' => {
                end_word(&mut words, &mut word, &mut in_word);
                if !words.is_empty() {
                    parts.push(std::mem::take(&mut words));
                }
            }
            '<' | '>' => {
                // The redirection's target is not an argument, nor is the
                // descriptor before it (`2>`).
                if in_word && word.chars().all(|c| c.is_ascii_digit()) {
                    word.clear();
                    in_word = false;
                }
                end_word(&mut words, &mut word, &mut in_word);
                while chars.peek().is_some_and(|c| matches!(c, '>' | '<' | '&')) {
                    chars.next();
                }
                while chars.peek().is_some_and(|c| c.is_whitespace()) {
                    chars.next();
                }
                while chars
                    .peek()
                    .is_some_and(|c| !c.is_whitespace() && !";|&()<>".contains(*c))
                {
                    chars.next();
                }
            }
            c if c.is_whitespace() => end_word(&mut words, &mut word, &mut in_word),
            c => {
                in_word = true;
                word.push(c);
            }
        }
    }
    end_word(&mut words, &mut word, &mut in_word);
    if !words.is_empty() {
        parts.push(words);
    }
    parts
}

/// Wrappers that run the command after their options.
const WRAPPERS: [&str; 10] = [
    "sudo", "doas", "env", "command", "builtin", "exec", "nice", "nohup", "time", "xargs",
];

/// `words` without leading `VAR=value` assignments, wrappers and their
/// options, and with the program's basename.
pub(crate) fn unwrap(words: &[String]) -> Vec<String> {
    let mut w: Vec<String> = words.to_vec();
    loop {
        let Some(first) = w.first() else {
            return w;
        };
        let assignment = first.split_once('=').is_some_and(|(name, _)| {
            !name.is_empty()
                && !name.starts_with(|c: char| c.is_ascii_digit())
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        });
        let base = first.rsplit('/').next().unwrap_or(first).to_string();
        if assignment {
            w.remove(0);
        } else if WRAPPERS.contains(&base.as_str()) || base == "timeout" {
            w.remove(0);
            while w.first().is_some_and(|o| o.starts_with('-')) {
                w.remove(0);
            }
            if base == "timeout" && !w.is_empty() {
                w.remove(0);
            }
        } else {
            w[0] = base;
            return w;
        }
    }
}

/// Why one simple command destroys work; `depth` bounds `sh -c` nesting.
fn part(words: &[String], s: &Session, origin: &Session, depth: u8) -> Option<String> {
    let program = words.first()?.as_str();
    let args = &words[1..];
    match program {
        "sh" | "bash" | "zsh" | "dash" | "eval" if depth < 3 => {
            let script = match program {
                "eval" => args.join(" "),
                _ => {
                    let at = args.iter().position(|a| a == "-c")?;
                    args.get(at + 1)?.clone()
                }
            };
            eval_parts(&script, s, origin, depth + 1)
        }
        "rm" => {
            let (opts, paths) = split_options(args);
            let recursive = opts
                .iter()
                .any(|o| *o == "--recursive" || (short(o) && o.contains(['r', 'R'])));
            recursive
                .then(|| kept(&paths, s, origin, true, "deletes"))
                .flatten()
        }
        "rmdir" => {
            let (_, paths) = split_options(args);
            kept(&paths, s, origin, true, "removes")
        }
        "find" if find_deletes(args) => {
            let follows_symlinks = args
                .iter()
                .any(|a| matches!(a.as_str(), "-L" | "-H" | "-follow"));
            let starts: Vec<&str> = args
                .iter()
                .map(String::as_str)
                .skip_while(|a| matches!(*a, "-H" | "-L" | "-P"))
                .take_while(|a| !a.starts_with('-') && *a != "(" && *a != "!")
                .collect();
            let starts = if starts.is_empty() { vec!["."] } else { starts };
            kept(&starts, s, origin, !follows_symlinks, "deletes files under")
        }
        "git" => git_part(args, s, origin),
        "gh" => match (
            args.first().map(String::as_str),
            args.get(1).map(String::as_str),
        ) {
            (Some("repo"), Some("delete")) => Some("deletes a GitHub repository".into()),
            (Some("release"), Some("delete")) => Some("deletes a GitHub release".into()),
            _ => None,
        },
        "dropdb" => Some("drops a database".into()),
        "docker" | "podman" => {
            let words: Vec<&str> = args
                .iter()
                .map(String::as_str)
                .filter(|a| !a.starts_with('-'))
                .collect();
            match words.as_slice() {
                ["volume", "rm" | "remove" | "prune", ..] => {
                    Some("deletes Docker volumes and their data".into())
                }
                ["system", "prune", ..] => Some("prunes Docker's data".into()),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Whether a `find` deletes what it finds: `-delete`, or `-exec rm -r`.
fn find_deletes(args: &[String]) -> bool {
    args.iter().enumerate().any(|(i, a)| match a.as_str() {
        "-delete" => true,
        "-exec" | "-execdir" | "-ok" | "-okdir" => {
            let cmd = unwrap(&args[i + 1..]);
            cmd.first().is_some_and(|p| p == "rm" || p == "rmdir")
                && (cmd[0] == "rmdir"
                    || cmd[1..]
                        .iter()
                        .take_while(|w| *w != ";" && *w != "+")
                        .any(|o| o == "--recursive" || (short(o) && o.contains(['r', 'R']))))
        }
        _ => false,
    })
}

/// A short-option cluster (`-rf`), not a long option or a lone `-`.
fn short(o: &str) -> bool {
    o.starts_with('-') && !o.starts_with("--") && o.len() > 1
}

/// The options and the other arguments; everything after `--` is the latter.
fn split_options(args: &[String]) -> (Vec<&str>, Vec<&str>) {
    let mut opts = Vec::new();
    let mut rest = Vec::new();
    let mut done = false;
    for a in args {
        if done || !a.starts_with('-') || a == "-" {
            rest.push(a.as_str());
        } else if a == "--" {
            done = true;
        } else {
            opts.push(a.as_str());
        }
    }
    (opts, rest)
}

/// Why deleting `paths` loses work: the first that isn't throwaway (or
/// strictly inside the session's isolated linked worktree when
/// `allow_worktree` is true), or that none are named (they come from stdin).
fn kept(
    paths: &[&str],
    s: &Session,
    origin: &Session,
    allow_worktree: bool,
    verb: &str,
) -> Option<String> {
    if paths.is_empty() {
        return Some(format!("{verb} paths it doesn't name"));
    }
    paths
        .iter()
        .find(|p| {
            let throwaway = if s.trusted_cwd {
                disposable(p, s.cwd)
            } else {
                expand_path(p).is_some_and(|e| Path::new(&e).is_absolute()) && in_temp(p, s.cwd)
            };
            !throwaway && !(allow_worktree && s.inside_isolated_worktree(p, origin))
        })
        .map(|p| format!("{verb} `{p}`"))
}

/// The temp dirs: deleting or writing inside them is never asked about.
pub fn temp_roots() -> Vec<PathBuf> {
    let mut roots = vec![PathBuf::from("/tmp"), PathBuf::from("/private/tmp")];
    for dir in [
        Some(std::env::temp_dir()),
        std::env::var_os("TMPDIR").map(PathBuf::from),
    ]
    .into_iter()
    .flatten()
    {
        let dir = normalize(&dir);
        if dir.components().count() > 2 {
            if let Ok(rest) = dir.strip_prefix("/var") {
                roots.push(Path::new("/private/var").join(rest));
            }
            roots.push(dir);
        }
    }
    roots
}

/// Expands leading `~` and `$TMPDIR`; `None` if empty or still holding a
/// variable, command substitution, or `~`.
fn expand_path(path: &str) -> Option<String> {
    let tmp = std::env::temp_dir();
    let tmp = tmp.to_string_lossy();
    let tmp = tmp.trim_end_matches('/');
    let mut p = path.to_string();
    for var in ["${TMPDIR}", "$TMPDIR"] {
        if let Some(rest) = p.strip_prefix(var)
            && (rest.is_empty() || rest.starts_with('/'))
        {
            p = format!("{tmp}{rest}");
        }
    }
    if p == "~" || p.starts_with("~/") {
        let home = std::env::var_os("HOME")?;
        p = format!("{}{}", home.to_string_lossy(), &p[1..]);
    }
    if p.is_empty() || p.contains(['$', '`', '~']) {
        return None;
    }
    Some(p)
}

/// `path` with `~` and `$TMPDIR` expanded, made absolute against `cwd` and
/// with `.` and `..` resolved; `None` if it holds a variable, a command or
/// a glob before its last component.
pub fn resolve(path: &str, cwd: &Path) -> Option<PathBuf> {
    let p = expand_path(path)?;
    let path = normalize(&cwd.join(&p));
    // A glob in the last component stays inside its folder; anywhere else
    // it could match folders that aren't.
    let parent_glob = path
        .parent()
        .is_some_and(|d| d.to_string_lossy().contains(['*', '?', '[']));
    (!parent_glob).then_some(path)
}

/// Resolves `raw` against `cwd` following existing symlinks at each component
/// so `symlink/../other` resolves the same way the OS does. Returns `None` if
/// `raw` cannot be expanded, `cwd` cannot be canonicalized, or an existing
/// component is a dangling symlink whose target cannot be verified.
fn resolve_on_disk(raw: &str, cwd: &Path) -> Option<PathBuf> {
    let expanded = expand_path(raw)?;
    let path = Path::new(&expanded);
    let mut cur = if path.is_absolute() {
        PathBuf::new()
    } else {
        std::fs::canonicalize(cwd).ok()?
    };
    let mut missing = false;
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => cur.push(p.as_os_str()),
            Component::RootDir => {
                cur.push(comp.as_os_str());
                missing = false;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                cur.pop();
                if missing && std::fs::symlink_metadata(&cur).is_ok() {
                    cur = std::fs::canonicalize(&cur).ok()?;
                    missing = false;
                }
            }
            Component::Normal(name) => {
                cur.push(name);
                if !missing {
                    match std::fs::symlink_metadata(&cur) {
                        Ok(_) => {
                            cur = std::fs::canonicalize(&cur).ok()?;
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                            missing = true;
                        }
                        Err(_) => return None,
                    }
                }
            }
        }
    }
    Some(cur)
}

/// `path` with `.` and `..` resolved without touching the disk.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

/// Whether `path` is strictly inside a temp dir ([`temp_roots`]).
pub fn in_temp(path: &str, cwd: &Path) -> bool {
    let Some(p) = resolve(path, cwd) else {
        return false;
    };
    temp_roots()
        .iter()
        .any(|root| p != *root && p.starts_with(root))
}

/// Whether deleting `path` loses nothing worth keeping: inside the
/// session's folder, it is under one of [`DISPOSABLE`]; elsewhere, inside a
/// temp dir. (A session whose folder is in a temp dir keeps its work.)
fn disposable(path: &str, cwd: &Path) -> bool {
    let Some(p) = resolve(path, cwd) else {
        return false;
    };
    match p.strip_prefix(normalize(cwd)) {
        Ok(rel) => rel.components().any(|c| match c {
            Component::Normal(name) => DISPOSABLE.iter().any(|d| name == *d),
            _ => false,
        }),
        Err(_) => in_temp(path, cwd),
    }
}

/// Why a `git` command destroys work.
fn git_part(args: &[String], s: &Session, origin: &Session) -> Option<String> {
    // Global options before the subcommand.
    let mut i = 0;
    let mut dir = s.cwd.to_path_buf();
    let mut explicit_tree = false;
    while let Some(a) = args.get(i) {
        match a.as_str() {
            "-C" => {
                dir = dir.join(args.get(i + 1)?);
                i += 2;
            }
            a if a.starts_with("-C") && a.len() > 2 => {
                dir = dir.join(&a[2..]);
                i += 1;
            }
            "--git-dir" | "--work-tree" => {
                explicit_tree = true;
                i += 2;
            }
            a if a.starts_with("--git-dir=") || a.starts_with("--work-tree=") => {
                explicit_tree = true;
                i += 1;
            }
            "-c" | "--namespace" => i += 2,
            a if a.starts_with('-') => i += 1,
            _ => break,
        }
    }
    let other;
    let s = if dir != s.cwd {
        other = Session::new(&dir);
        &other
    } else {
        s
    };
    let own_worktree = !explicit_tree && s.isolated_worktree() && same_root(s, origin);
    let sub = args.get(i)?.as_str();
    let rest = &args[i + 1..];
    let (opts, words) = split_options(rest);
    let has = |long: &[&str], letters: &[char]| {
        opts.iter().any(|o| {
            long.iter()
                .any(|l| *o == *l || o.starts_with(&format!("{l}=")))
                || (short(o) && o.contains(letters))
        })
    };
    match sub {
        "push" => push(rest, s),
        "reset" if has(&["--hard"], &[]) && !own_worktree => {
            Some("`git reset --hard` discards uncommitted changes and can drop commits".into())
        }
        "clean" if has(&["--force"], &['f']) && !has(&["--dry-run"], &['n']) && !own_worktree => {
            Some("`git clean -f` deletes untracked files".into())
        }
        "checkout"
            if !own_worktree
                && (rest.iter().any(|a| a == "--" || a == ".") || has(&["--force"], &['f']))
                && s.dirty() =>
        {
            Some("discards uncommitted changes".into())
        }
        "restore"
            if !own_worktree
                && !words.is_empty()
                && (!has(&["--staged"], &['S']) || has(&["--worktree"], &['W']))
                && s.dirty() =>
        {
            Some("discards uncommitted changes".into())
        }
        "branch"
            if has(&["-D"], &['D'])
                || (has(&["--delete"], &['d']) && has(&["--force"], &['f'])) =>
        {
            let own = s.own_branch();
            words
                .iter()
                .find(|b| Some(**b) != own)
                .map(|b| format!("force-deletes branch `{b}`"))
        }
        "worktree" if matches!(words.first(), Some(&("remove" | "rm"))) => {
            let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
            let own = s.root().map(canon);
            words[1..]
                .iter()
                .find(|p| own.is_none() || resolve(p, s.cwd).map(|p| canon(&p)) != own)
                .map(|p| format!("removes worktree `{p}`"))
        }
        _ => None,
    }
}

/// Why a `git push` with these arguments loses commits on the remote: it
/// forces, deletes or mirrors, and touches a branch that isn't the
/// session's own.
fn push(args: &[String], s: &Session) -> Option<String> {
    let mut force = false;
    let mut delete = false;
    let mut positional = Vec::new();
    let mut it = args.iter();
    let mut all = false;
    while let Some(a) = it.next() {
        match a.as_str() {
            "--mirror" | "--prune" => {
                return Some(format!("`git push {a}` rewrites the remote's branches"));
            }
            "--all" | "--branches" => all = true,
            "--force" | "--force-if-includes" => force = true,
            a if a.starts_with("--force-with-lease") => force = true,
            "--delete" => delete = true,
            "--repo" | "--receive-pack" | "--exec" | "-o" | "--push-option" => {
                it.next();
            }
            a if a.starts_with("--") => {}
            a if short(a) => {
                force |= a.contains('f');
                delete |= a.contains('d');
            }
            a => positional.push(a),
        }
    }
    if all && (force || delete) {
        return Some("force-pushes every branch".into());
    }
    let refspecs = positional.get(1..).unwrap_or_default();
    let forced = |r: &&&str| r.starts_with('+') || r.starts_with(':') || force || delete;
    let own = s.own_branch();
    let target = |r: &str| -> String {
        let r = r.trim_start_matches('+');
        let dst = r.rsplit_once(':').map_or(r, |(_, d)| d);
        dst.trim_start_matches("refs/heads/").to_string()
    };
    if refspecs.is_empty() {
        // The current branch (or what push.default picks).
        return ((force || delete) && own.is_none())
            .then(|| "force-pushes a branch that isn't the session's own".into());
    }
    refspecs
        .iter()
        .filter(forced)
        .map(|r| target(r))
        .find(|t| Some(t.as_str()) != own)
        .map(|t| {
            if delete || t.is_empty() {
                format!("deletes `{t}` on the remote")
            } else {
                format!("force-pushes `{t}`, a branch that isn't the session's own")
            }
        })
}

/// Why `text`, if it reaches a database client, destroys data: `DROP`,
/// `TRUNCATE`, or a `DELETE` without `WHERE`.
fn sql(text: &str) -> Option<String> {
    let words: Vec<&str> = text
        .split(|c: char| c.is_whitespace() || c == '|' || c == ';')
        .collect();
    let client = words.iter().any(|w| {
        let base = w.trim_matches(['"', '\'']).rsplit('/').next().unwrap_or(w);
        DB_CLIENTS.contains(&base)
    });
    if !client {
        return None;
    }
    let upper = text.to_uppercase();
    for statement in upper.split(';') {
        let w: Vec<&str> = statement
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .filter(|w| !w.is_empty())
            .collect();
        for (i, word) in w.iter().enumerate() {
            let next = w.get(i + 1).copied();
            match *word {
                "DROP" if matches!(next, Some("TABLE" | "DATABASE" | "SCHEMA" | "COLLECTION")) => {
                    return Some(format!("drops a {}", next.unwrap_or("").to_lowercase()));
                }
                "TRUNCATE" => return Some("truncates a table".into()),
                "DELETE" if next == Some("FROM") && !w[i..].contains(&"WHERE") => {
                    return Some("deletes every row of a table".into());
                }
                _ => {}
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("agentex-destr-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn deleting_work_asks_and_throwaway_paths_dont() {
        // A folder outside the temp dirs, so its own files are not throwaway.
        let cwd = Path::new("/Users/someone/project");
        for cmd in [
            "rm -rf src",
            "rm -r .",
            "rm -rf ~",
            "rm -rf /",
            "rm -rf ~/code",
            "rm -fr *",
            "rm -R docs",
            "rm --recursive docs",
            "sudo rm -rf /usr/local/x",
            "/bin/rm -rf src",
            "cd x && rm -rf ../y",
            "rm -rf target/../src",
            "rm -rf $HOME/x",
            "rm -rf /tmp",
            "find . | xargs rm -rf",
            "rmdir docs",
            "find . -name '*.rs' -delete",
            "find -delete",
            "find . -name x -exec rm -rf {} +",
            "bash -c 'rm -rf src'",
            "echo $(rm -rf src)",
            "timeout 10 rm -rf src",
            "rm -rf ~/build",
        ] {
            assert!(check(cmd, cwd).is_some(), "{cmd}");
        }
        for cmd in [
            "rm file.txt",
            "rm -f a b",
            "rm -rf /tmp/agentex-x",
            "rm -rf /private/tmp/x /tmp/y/z",
            "rm -rf $TMPDIR/x",
            "rm -rf target",
            "rm -rf ./node_modules dist build/out",
            "rm -rf crates/app/target/debug",
            "rm -rf .cache/*",
            "find /tmp/x -name '*.o' -delete",
            "find target -delete",
            "find . -name x -exec rm {} +",
            "rm -rf target 2>/dev/null",
            "rmdir /tmp/empty",
            "ls -la",
            "echo 'rm -rf /'",
            "grep -r 'rm -rf' .",
        ] {
            assert!(check(cmd, cwd).is_none(), "{cmd}");
        }
        let tmp = std::env::temp_dir().join("agentex-y");
        assert!(check(&format!("rm -rf {}", tmp.display()), cwd).is_none());
    }

    #[test]
    fn git_that_loses_work_asks() {
        let dir = scratch("git");
        let (main_dir, wt) = crate::worktree::task_fixture(&dir);
        let run_in = |cwd: &Path, args: &[&str]| {
            assert!(
                Command::new("git")
                    .args(args)
                    .current_dir(cwd)
                    .status()
                    .unwrap()
                    .success(),
                "git {:?} in {}",
                args,
                cwd.display()
            )
        };
        // A second linked worktree on its own branch, to verify cross-worktree
        // `git -C` still asks.
        let wt2 = dir.join("proj-t2");
        run_in(
            &main_dir,
            &["worktree", "add", "-q", "-b", "t2", wt2.to_str().unwrap()],
        );
        // A linked worktree checked out on a shared branch (`develop`): must
        // NOT get the isolated-worktree relaxation.
        let wt_shared = dir.join("proj-develop");
        run_in(
            &main_dir,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "develop",
                wt_shared.to_str().unwrap(),
            ],
        );

        // The fixture's task branch is `t`. Shared/external git operations
        // still ask in a linked worktree.
        for cmd in [
            "git push --force origin main",
            "git push -f origin other",
            "git push --force-with-lease origin other",
            "git push origin +other",
            "git push origin :other",
            "git push --delete origin other",
            "git push --mirror",
            "git branch -D other",
            "git branch -d -f other",
            "git worktree remove ../elsewhere",
            "cargo build && git push -f origin main",
        ] {
            assert!(check(cmd, &wt).is_some(), "{cmd}");
        }
        // Working-tree discards inside the linked worktree itself do not ask.
        for cmd in [
            "git push -u origin t",
            "git push --force origin t",
            "git push -f",
            "git push --force-with-lease origin HEAD:t",
            "git push origin +t",
            "git reset --hard",
            "git reset --hard origin/main",
            "git clean -fdx",
            "git clean -f",
            "git clean -n -f",
            "git clean -nd",
            "git reset --soft HEAD~1",
            "git reset HEAD file",
            "git branch -d merged",
            "git branch -D t",
            "git checkout -- .",
            "git restore .",
            "git status",
            "git commit -m 'git reset --hard'",
        ] {
            assert!(check(cmd, &wt).is_none(), "{cmd}");
        }
        assert!(check(&format!("git worktree remove {}", wt.display()), &wt).is_none());

        // `git -C` to a subdirectory of the same linked worktree is allowed.
        let sub = wt.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        assert!(check("git -C sub reset --hard", &wt).is_none());
        assert!(check("git -Csub clean -fd", &wt).is_none());

        // Make both `wt` and `main_dir` dirty with a tracked file.
        for repo in [&wt, &main_dir, &wt_shared] {
            std::fs::write(repo.join("tracked.txt"), "a").unwrap();
            run_in(repo, &["add", "tracked.txt"]);
            run_in(
                repo,
                &[
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "commit",
                    "-qm",
                    "x",
                ],
            );
            std::fs::write(repo.join("tracked.txt"), "b").unwrap();
        }

        // Dirty discards in the linked worktree (`t`) do not ask.
        for cmd in [
            "git checkout -- .",
            "git checkout -- tracked.txt",
            "git checkout -f main",
            "git restore .",
            "git restore tracked.txt",
            "git restore --staged .",
        ] {
            assert!(check(cmd, &wt).is_none(), "{cmd}");
        }

        // Main checkout keeps full confirmation for every discard and force push.
        for cmd in [
            "git push -f",
            "git reset --hard",
            "git reset --hard origin/main",
            "git clean -f",
            "git clean -fdx",
            "git checkout -- .",
            "git checkout -f",
            "git restore .",
        ] {
            assert!(check(cmd, &main_dir).is_some(), "main: {cmd}");
        }
        assert!(check("git restore --staged .", &main_dir).is_none());

        // Linked worktree on a shared branch (`develop`) keeps full confirmation.
        for cmd in [
            "git reset --hard",
            "git clean -f",
            "git checkout -- .",
            "git restore .",
        ] {
            assert!(check(cmd, &wt_shared).is_some(), "shared wt: {cmd}");
        }

        // `git -C` or `--git-dir` / `cd` pointing to main checkout or another
        // linked worktree must ask.
        let main_s = main_dir.display();
        let wt2_s = wt2.display();
        for cmd in [
            format!("git -C {main_s} reset --hard"),
            format!("git -C{main_s} reset --hard"),
            format!("git -C {main_s} clean -f"),
            format!("git -C {main_s} checkout -- ."),
            format!("git -C {main_s} restore ."),
            format!("git -C {wt2_s} reset --hard"),
            format!("git --git-dir={main_s}/.git --work-tree={main_s} reset --hard"),
            format!("cd {main_s} && git reset --hard"),
            format!("cd {wt2_s} && git reset --hard"),
            "cd .. && git reset --hard".into(),
            "cd $OTHER && git reset --hard".into(),
            "cd - && git reset --hard".into(),
        ] {
            assert!(check(&cmd, &wt).is_some(), "escape: {cmd}");
        }
        // Main checkout targeting a linked worktree via `-C` still asks.
        assert!(check(&format!("git -C {} reset --hard", wt.display()), &main_dir).is_some());
    }

    #[test]
    fn deleting_inside_linked_worktree_does_not_ask_but_escapes_and_main_do() {
        let dir = scratch("wt-rm");
        let (main_dir, wt) = crate::worktree::task_fixture(&dir);
        let sub = wt.join("src/nested");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(main_dir.join("src")).unwrap();

        // A real directory outside `std::env::temp_dir()` so `in_temp` is false.
        let outside_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        assert!(!in_temp(&outside_dir.to_string_lossy(), &wt));

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside_dir, wt.join("escape")).unwrap();
            std::os::unix::fs::symlink(outside_dir.join("nonexistent-target"), wt.join("dangling"))
                .unwrap();
            std::os::unix::fs::symlink(&wt, wt.join("root_link")).unwrap();
            std::os::unix::fs::symlink(wt.join("src"), wt.join("inner_link")).unwrap();
        }

        // Main checkout still asks for every non-disposable delete.
        for cmd in [
            "rm -rf src",
            "rmdir src",
            "find src -delete",
            "find src -exec rm -rf {} +",
        ] {
            assert!(check(cmd, &main_dir).is_some(), "main: {cmd}");
        }

        // Strictly inside the linked worktree: allowed without asking.
        for cmd in [
            "rm -rf src",
            "rm -r src/nested",
            "rm --recursive ./src/nested",
            "rm -rf src/../src/nested",
            "rm -rf src/*",
            "rm -rf src/*.tmp",
            "rmdir src/nested",
            "find src -name '*.rs' -delete",
            "find src -name x -exec rm -rf {} +",
            "cd src && rm -rf nested",
            &format!("rm -rf {}", wt.join("src").display()),
        ] {
            assert!(check(cmd, &wt).is_none(), "wt allowed: {cmd}");
        }
        // Inside a subdirectory of the linked worktree, `.` is strictly inside
        // the worktree root.
        for cmd in ["rm -rf .", "find . -delete", "find -delete"] {
            assert!(check(cmd, &sub).is_none(), "sub allowed: {cmd}");
        }
        #[cfg(unix)]
        assert!(check("rm -rf inner_link", &wt).is_none());

        // Worktree root itself, escapes, variables, globs, stdin, symlinks
        // escaping, or external commands must still ask.
        for cmd in [
            "rm -rf .",
            "rm -rf ./",
            &format!("rm -rf {}", wt.display()),
            "rm -rf src/..",
            "rmdir .",
            "find . -delete",
            "find -delete",
            "find . -name '*.rs' -exec rm -rf {} +",
            "find -L src -delete",
            "find src | xargs rm -rf",
            "rm -rf ~/code",
            "rm -rf /Users/someone/other",
            "rm -rf src ~/code",
            "rm -rf $HOME/x",
            "rm -rf $VAR",
            "rm -rf *",
            "rm -rf ./*",
            "rm -rf .*",
            "rm -rf */foo",
            "rm -rf src/*/",
            "cd && rm -rf code",
            "cd $OTHER && rm -rf src",
            "cd - && rm -rf src",
            "psql -c 'DROP TABLE users'",
            "dropdb prod",
            "docker volume prune -f",
            "docker system prune -a",
            "gh repo delete me/x --yes",
            "gh release delete v1",
        ] {
            assert!(check(cmd, &wt).is_some(), "wt must ask: {cmd}");
        }

        #[cfg(unix)]
        for cmd in [
            "rm -rf escape",
            "rm -rf escape/",
            "rm -rf escape/src",
            "rm -rf escape/../other",
            "rm -rf dangling",
            "rm -rf root_link",
            "find escape -delete",
        ] {
            assert!(check(cmd, &wt).is_some(), "symlink must ask: {cmd}");
        }

        // Direct check on `inside_isolated_worktree` for sibling `..` paths
        // (independent of `in_temp` since test fixtures live under temp_dir).
        let s = Session::new(&wt);
        assert!(s.inside_isolated_worktree("src", &s));
        assert!(s.inside_isolated_worktree("src/nested", &s));
        assert!(!s.inside_isolated_worktree(".", &s));
        assert!(!s.inside_isolated_worktree("..", &s));
        assert!(!s.inside_isolated_worktree("../proj", &s));
        assert!(!s.inside_isolated_worktree("../proj/src", &s));
    }

    #[test]
    fn data_that_cant_come_back_asks() {
        let cwd = Path::new("/Users/someone/project");
        for cmd in [
            "psql -c 'DROP TABLE users'",
            "psql mydb -c \"truncate events\"",
            "echo 'DELETE FROM users;' | sqlite3 app.db",
            "mysql -e 'drop database prod'",
            "dropdb prod",
            "docker volume rm pgdata",
            "docker volume prune -f",
            "docker system prune -a",
            "gh repo delete me/x --yes",
            "gh release delete v1",
        ] {
            assert!(check(cmd, cwd).is_some(), "{cmd}");
        }
        for cmd in [
            "psql -c 'DELETE FROM users WHERE id = 3'",
            "psql -c 'SELECT * FROM users'",
            "grep 'DROP TABLE' migrations/*.sql",
            "git commit -m 'drop table users'",
            "docker volume ls",
            "docker rm abc",
            "gh release list",
        ] {
            assert!(check(cmd, cwd).is_none(), "{cmd}");
        }
    }
}
