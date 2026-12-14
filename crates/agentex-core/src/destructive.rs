//! The shell commands that are confirmed even in Full access: the ones that
//! destroy work that can't be recovered. One list for every engine
//! (agentex's own loop, Claude Code); see [`check`].
//!
//! - `rm -r`, `rmdir` and `find -delete` on anything but throwaway paths:
//!   inside the session's folder, under a build or cache dir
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
    if let Some(reason) = sql(cmd) {
        return Some(reason);
    }
    parts(cmd)
        .iter()
        .find_map(|words| part(&unwrap(words), &session, 0))
}

/// What a check needs to know about the session, looked up only when needed.
struct Session<'a> {
    cwd: &'a Path,
    branch: std::cell::OnceCell<Option<String>>,
    root: std::cell::OnceCell<Option<PathBuf>>,
}

impl<'a> Session<'a> {
    fn new(cwd: &'a Path) -> Self {
        Self {
            cwd,
            branch: Default::default(),
            root: Default::default(),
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

    /// Whether the working tree has uncommitted changes (or it can't tell).
    fn dirty(&self) -> bool {
        git(self.cwd, &["status", "--porcelain", "--untracked-files=no"])
            .is_none_or(|s| !s.is_empty())
    }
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
fn parts(cmd: &str) -> Vec<Vec<String>> {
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
fn unwrap(words: &[String]) -> Vec<String> {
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
fn part(words: &[String], s: &Session, depth: u8) -> Option<String> {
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
            if let Some(reason) = sql(&script) {
                return Some(reason);
            }
            parts(&script)
                .iter()
                .find_map(|w| part(&unwrap(w), s, depth + 1))
        }
        "rm" => {
            let (opts, paths) = split_options(args);
            let recursive = opts
                .iter()
                .any(|o| *o == "--recursive" || (short(o) && o.contains(['r', 'R'])));
            recursive.then(|| kept(&paths, s, "deletes")).flatten()
        }
        "rmdir" => {
            let (_, paths) = split_options(args);
            kept(&paths, s, "removes")
        }
        "find" if find_deletes(args) => {
            let starts: Vec<&str> = args
                .iter()
                .map(String::as_str)
                .skip_while(|a| matches!(*a, "-H" | "-L" | "-P"))
                .take_while(|a| !a.starts_with('-') && *a != "(" && *a != "!")
                .collect();
            let starts = if starts.is_empty() { vec!["."] } else { starts };
            kept(&starts, s, "deletes files under")
        }
        "git" => git_part(args, s),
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

/// Why deleting `paths` loses work: the first that isn't throwaway, or
/// that none are named (they come from stdin).
fn kept(paths: &[&str], s: &Session, verb: &str) -> Option<String> {
    if paths.is_empty() {
        return Some(format!("{verb} paths it doesn't name"));
    }
    paths
        .iter()
        .find(|p| !disposable(p, s.cwd))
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

/// `path` with `~` and `$TMPDIR` expanded, made absolute against `cwd` and
/// with `.` and `..` resolved; `None` if it holds a variable, a command or
/// a glob before its last component.
pub fn resolve(path: &str, cwd: &Path) -> Option<PathBuf> {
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
    let path = normalize(&cwd.join(&p));
    // A glob in the last component stays inside its folder; anywhere else
    // it could match folders that aren't.
    let parent_glob = path
        .parent()
        .is_some_and(|d| d.to_string_lossy().contains(['*', '?', '[']));
    (!parent_glob).then_some(path)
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
fn git_part(args: &[String], s: &Session) -> Option<String> {
    // Global options before the subcommand.
    let mut i = 0;
    let mut dir = s.cwd.to_path_buf();
    while let Some(a) = args.get(i) {
        match a.as_str() {
            "-C" => {
                dir = dir.join(args.get(i + 1)?);
                i += 2;
            }
            "-c" | "--git-dir" | "--work-tree" | "--namespace" => i += 2,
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
        "reset" if has(&["--hard"], &[]) => {
            Some("`git reset --hard` discards uncommitted changes and can drop commits".into())
        }
        "clean" if has(&["--force"], &['f']) && !has(&["--dry-run"], &['n']) => {
            Some("`git clean -f` deletes untracked files".into())
        }
        "checkout"
            if (rest.iter().any(|a| a == "--" || a == ".") || has(&["--force"], &['f']))
                && s.dirty() =>
        {
            Some("discards uncommitted changes".into())
        }
        "restore"
            if !words.is_empty()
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
        let (main_dir, wt) = crate::worktree::task_fixture(&scratch("git"));
        // The fixture's task branch is `t`.
        for cmd in [
            "git push --force origin main",
            "git push -f origin other",
            "git push --force-with-lease origin other",
            "git push origin +other",
            "git push origin :other",
            "git push --delete origin other",
            "git push --mirror",
            "git reset --hard",
            "git reset --hard origin/main",
            "git clean -fdx",
            "git clean -f",
            "git branch -D other",
            "git branch -d -f other",
            "git worktree remove ../elsewhere",
            "cargo build && git push -f origin main",
        ] {
            assert!(check(cmd, &wt).is_some(), "{cmd}");
        }
        for cmd in [
            "git push -u origin t",
            "git push --force origin t",
            "git push -f",
            "git push --force-with-lease origin HEAD:t",
            "git push origin +t",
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
        // On a shared branch, no push that forces is the session's own.
        assert!(check("git push -f", &main_dir).is_some());
        // Discarding changes asks only when there are some.
        std::fs::write(wt.join("tracked.txt"), "a").unwrap();
        let run = |args: &[&str]| {
            assert!(
                Command::new("git")
                    .args(args)
                    .current_dir(&wt)
                    .status()
                    .unwrap()
                    .success()
            )
        };
        run(&["add", "tracked.txt"]);
        run(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "x",
        ]);
        std::fs::write(wt.join("tracked.txt"), "b").unwrap();
        for cmd in ["git checkout -- .", "git restore .", "git checkout -f main"] {
            assert!(check(cmd, &wt).is_some(), "{cmd}");
        }
        assert!(check("git restore --staged .", &wt).is_none());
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
