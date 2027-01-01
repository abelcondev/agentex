//! Startup concerns of a bundled app: Finder starts it in `/` with launchd's
//! bare environment, so the folder and the shell environment are restored here.

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use agentex_core::session;

use crate::worktree::{linked_worktree, path_key};

/// Whether this binary runs from inside a `.app` bundle.
pub fn is_bundled() -> bool {
    std::env::current_exe()
        .map(|p| p.to_string_lossy().contains(".app/Contents/MacOS/"))
        .unwrap_or(false)
}

const MARKER: &str = "__AGENTEX_ENV__";
const SHELL_TIMEOUT: Duration = Duration::from_secs(5);

/// Copies the user's login shell environment (PATH, API keys exported from
/// the shell's rc files) into this process.
///
/// Must run before any other thread starts: it calls `set_var`.
pub fn import_login_env() {
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into());
    match login_env(&shell) {
        Ok(vars) => {
            for (k, v) in vars {
                if matches!(k.as_str(), "PWD" | "OLDPWD" | "SHLVL" | "_") {
                    continue;
                }
                // SAFETY: called from main before the runtime or any thread exists.
                unsafe { std::env::set_var(k, v) };
            }
        }
        Err(e) => eprintln!("could not read the environment of {shell}: {e:#}"),
    }
}

fn login_env(shell: &str) -> anyhow::Result<Vec<(String, String)>> {
    // Interactive too: keys are often exported from ~/.zshrc, which only
    // interactive shells read. The marker skips whatever the rc files print.
    let mut child = Command::new(shell)
        .args([
            "-l",
            "-i",
            "-c",
            &format!("printf '{MARKER}'; /usr/bin/env -0"),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut stdout = child.stdout.take().expect("piped stdout");
    let reader = std::thread::spawn(move || {
        let mut out = Vec::new();
        let _ = stdout.read_to_end(&mut out);
        out
    });
    let start = Instant::now();
    loop {
        if child.try_wait()?.is_some() {
            break;
        }
        if start.elapsed() > SHELL_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("timed out after {}s", SHELL_TIMEOUT.as_secs());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let out = reader.join().unwrap_or_default();
    Ok(parse_env(&String::from_utf8_lossy(&out)))
}

/// Parses `env -0` output that follows the last marker.
fn parse_env(out: &str) -> Vec<(String, String)> {
    let Some((_, env)) = out.rsplit_once(MARKER) else {
        return Vec::new();
    };
    env.split('\0')
        .filter_map(|entry| entry.split_once('='))
        .filter(|(k, _)| !k.is_empty() && !k.contains(char::is_whitespace))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// Whether `dir` is the user's home directory.
fn is_home(dir: &Path) -> bool {
    std::env::var_os("HOME").is_some_and(|home| path_key(dir) == path_key(Path::new(&home)))
}

/// What the app remembers of the user's folders between launches: the one
/// open last, and those removed from the sidebar.
#[derive(Clone, Debug)]
pub struct Folders {
    dir: PathBuf,
}

impl Folders {
    /// The folders remembered in the files of `dir`.
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    fn last_file(&self) -> PathBuf {
        self.dir.join("last-folder")
    }

    fn hidden_file(&self) -> PathBuf {
        self.dir.join("hidden-folders")
    }

    /// The project open when the app last ran, if it still exists and wasn't
    /// removed from the sidebar.
    pub fn last(&self) -> Option<PathBuf> {
        let text = std::fs::read_to_string(self.last_file()).ok()?;
        let dir = PathBuf::from(text.trim());
        if !dir.is_dir() {
            return None;
        }
        // Versions before the empty state saved the home directory when no
        // folder was chosen, without the line end `remember` writes.
        if !text.ends_with('\n') && is_home(&dir) {
            return None;
        }
        let mut keys = vec![path_key(&dir)];
        keys.extend(linked_worktree(&dir).map(|w| path_key(&w.main_cwd)));
        let removed = self.hidden().iter().any(|d| keys.contains(&path_key(d)));
        (!removed).then_some(dir)
    }

    /// The next launch opens on `dir`.
    pub fn remember(&self, dir: &Path) {
        let mut text = dir.to_string_lossy().into_owned();
        text.push('\n');
        let saved =
            std::fs::create_dir_all(&self.dir).and_then(|_| std::fs::write(self.last_file(), text));
        if let Err(e) = saved {
            eprintln!("could not save the last folder: {e}");
        }
    }

    /// The next launch opens on no project.
    pub fn forget_last(&self) {
        if let Err(e) = std::fs::remove_file(self.last_file())
            && e.kind() != io::ErrorKind::NotFound
        {
            eprintln!("could not forget the last folder: {e}");
        }
    }

    /// The folders the sidebar leaves out.
    pub fn hidden(&self) -> Vec<PathBuf> {
        read_hidden(&self.hidden_file()).unwrap_or_else(|e| {
            eprintln!("could not read the hidden folders: {e}");
            Vec::new()
        })
    }

    /// Leaves `dir` out of the sidebar, keeping its tasks; the list as it is
    /// now.
    pub fn hide(&self, dir: &Path) -> Vec<PathBuf> {
        hide_in(&self.hidden_file(), dir)
    }

    /// Puts `dir` back in the sidebar; the list as it is now.
    pub fn unhide(&self, dir: &Path) -> Vec<PathBuf> {
        unhide_in(&self.hidden_file(), dir)
    }
}

/// The folder of the conversation that stands in while no project is open: an
/// empty one of the app's own, so nothing of the user's is read or run there.
pub fn no_project_dir() -> PathBuf {
    session::data_dir().join("no-project")
}

/// Whether `dir` can be stored one path per line and read back unchanged.
fn path_round_trips(dir: &Path) -> bool {
    match dir.to_str() {
        Some(text) => !text.is_empty() && !text.contains('\n') && !text.contains('\r'),
        None => false,
    }
}

/// The folders listed in `file`, one path per line. A missing file is empty;
/// any other read error (including a file that is not UTF-8) is returned.
fn read_hidden(file: &Path) -> io::Result<Vec<PathBuf>> {
    let text = match std::fs::read_to_string(file) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    Ok(text
        .lines()
        .map(PathBuf::from)
        .filter(|dir| !dir.as_os_str().is_empty())
        .collect())
}

/// Writes `dirs` to `file` atomically: into a temporary file in the same
/// directory, then over `file` with a rename. Paths that cannot round-trip
/// through the one-per-line format are dropped with a log message instead of
/// being written lossily.
fn write_hidden(file: &Path, dirs: &[PathBuf]) {
    let mut text = String::new();
    for dir in dirs {
        if !path_round_trips(dir) {
            eprintln!("not saving hidden folder {dir:?}: its path can't be stored one per line");
            continue;
        }
        // `path_round_trips` just checked this.
        text.push_str(dir.to_str().expect("validated UTF-8 path"));
        text.push('\n');
    }
    let parent = file.parent().unwrap_or_else(|| Path::new("."));
    if let Err(e) = std::fs::create_dir_all(parent) {
        eprintln!("could not save the hidden folders: {e}");
        return;
    }
    let tmp = parent.join(format!(
        ".hidden-folders.{}.{}.tmp",
        std::process::id(),
        session::new_id()
    ));
    let saved = (|| -> io::Result<()> {
        let mut tmp_file = std::fs::File::create(&tmp)?;
        tmp_file.write_all(text.as_bytes())?;
        tmp_file.sync_all()?;
        std::fs::rename(&tmp, file)
    })();
    if let Err(e) = saved {
        eprintln!("could not save the hidden folders: {e}");
        let _ = std::fs::remove_file(&tmp);
    }
}

/// Adds `dir` to the folders in `file`; the list as it is now. A failed read
/// other than a missing file leaves the file untouched, and a path that
/// cannot round-trip through the file format is refused.
fn hide_in(file: &Path, dir: &Path) -> Vec<PathBuf> {
    let mut dirs = match read_hidden(file) {
        Ok(dirs) => dirs,
        Err(e) => {
            eprintln!("could not read the hidden folders: {e}");
            return Vec::new();
        }
    };
    if !dirs.iter().any(|d| d == dir) {
        if !path_round_trips(dir) {
            eprintln!("not hiding {dir:?}: its path can't be stored one per line");
        } else {
            dirs.push(dir.to_path_buf());
            write_hidden(file, &dirs);
        }
    }
    dirs
}

/// Takes `dir` out of the folders in `file`; the list as it is now. A failed
/// read other than a missing file leaves the file untouched.
fn unhide_in(file: &Path, dir: &Path) -> Vec<PathBuf> {
    let mut dirs = match read_hidden(file) {
        Ok(dirs) => dirs,
        Err(e) => {
            eprintln!("could not read the hidden folders: {e}");
            return Vec::new();
        }
    };
    let before = dirs.len();
    dirs.retain(|d| d != dir);
    if dirs.len() != before {
        write_hidden(file, &dirs);
    }
    dirs
}

/// The folder to open: the command-line argument, else the working directory
/// the app was started in from a terminal, else the last project. `None` when
/// there is none: `/` (as when launched from Finder) and the home directory (a
/// new terminal's) are not a choice of folder unless given as the argument.
pub fn initial_folder(
    arg: Option<PathBuf>,
    cwd: Option<PathBuf>,
    folders: &Folders,
) -> Option<PathBuf> {
    let path = arg
        .or_else(|| cwd.filter(|d| d != Path::new("/") && !is_home(d)))
        .or_else(|| folders.last())?;
    // Keep the user's spelling, but never persist a folder relative to a
    // future bundled launch's working directory. Do not resolve symlinks.
    Some(std::path::absolute(&path).unwrap_or(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_env_after_marker() {
        let out = format!("motd\n{MARKER}PATH=/a:/b\0KEY=x=y\0MULTI=1\n2\0\0");
        let vars = parse_env(&out);
        assert_eq!(
            vars,
            vec![
                ("PATH".into(), "/a:/b".into()),
                ("KEY".into(), "x=y".into()),
                ("MULTI".into(), "1\n2".into()),
            ]
        );
    }

    #[test]
    fn no_marker_no_vars() {
        assert!(parse_env("PATH=/x\0").is_empty());
    }

    /// A data directory of its own, with a project folder in it.
    fn profile() -> (Folders, PathBuf) {
        let dir = std::env::temp_dir().join(format!("agentex-folders-{}", session::new_id()));
        let project = dir.join("project");
        std::fs::create_dir_all(&project).unwrap();
        (Folders::new(dir.join("data")), project)
    }

    fn home() -> PathBuf {
        PathBuf::from(std::env::var_os("HOME").expect("HOME"))
    }

    #[test]
    fn explicit_folders_come_before_the_last_one() {
        let (folders, project) = profile();
        folders.remember(&project);
        let p = |s: &str| Some(PathBuf::from(s));
        assert_eq!(initial_folder(p("/arg"), p("/cwd"), &folders), p("/arg"));
        assert_eq!(initial_folder(None, p("/cwd"), &folders), p("/cwd"));
        assert_eq!(initial_folder(None, p("/"), &folders), Some(project));
    }

    #[test]
    fn a_fresh_profile_opens_no_folder() {
        let (folders, _) = profile();
        assert_eq!(initial_folder(None, None, &folders), None);
        assert_eq!(initial_folder(None, Some("/".into()), &folders), None);
        // A terminal's first folder is not a choice; the argument is.
        assert_eq!(initial_folder(None, Some(home()), &folders), None);
        assert_eq!(initial_folder(Some(home()), None, &folders), Some(home()));
    }

    #[test]
    fn the_last_folder_must_still_be_a_project() {
        let (folders, project) = profile();
        folders.remember(&project);
        assert_eq!(folders.last(), Some(project.clone()));
        // Removed from the sidebar, then put back.
        folders.hide(&project);
        assert_eq!(folders.last(), None);
        folders.unhide(&project);
        assert_eq!(folders.last(), Some(project.clone()));
        folders.forget_last();
        assert_eq!(folders.last(), None);
        folders.remember(&project);
        std::fs::remove_dir(&project).unwrap();
        assert_eq!(folders.last(), None);
    }

    #[test]
    fn only_a_home_directory_the_user_chose_is_restored() {
        let (folders, project) = profile();
        folders.remember(&project);
        // As older versions wrote it: a project, and the home they fell back to.
        std::fs::write(folders.last_file(), project.to_str().unwrap()).unwrap();
        assert_eq!(folders.last(), Some(project));
        std::fs::write(folders.last_file(), home().to_str().unwrap()).unwrap();
        assert_eq!(folders.last(), None);
        folders.remember(&home());
        assert_eq!(folders.last(), Some(home()));
    }

    #[test]
    fn initial_folder_is_absolute_without_resolving_symlinks() {
        let (folders, _) = profile();
        let open = |s: &str| initial_folder(Some(PathBuf::from(s)), None, &folders).unwrap();
        assert_eq!(open("."), std::path::absolute(".").unwrap());
        assert_eq!(open("../repo"), std::path::absolute("../repo").unwrap());
        assert_eq!(
            open("/tmp/link/../repo"),
            PathBuf::from("/tmp/link/../repo")
        );
    }

    #[test]
    fn hidden_folders_are_saved_and_read_back() {
        let dir = std::env::temp_dir().join(format!("agentex-hidden-{}", session::new_id()));
        let file = dir.join("hidden-folders");
        let _ = std::fs::remove_dir_all(&dir);
        // Nothing saved yet: nothing hidden.
        assert_eq!(read_hidden(&file).unwrap(), Vec::<PathBuf>::new());
        assert_eq!(
            hide_in(&file, Path::new("/w/one")),
            vec![PathBuf::from("/w/one")]
        );
        // Hiding it again changes nothing.
        assert_eq!(
            hide_in(&file, Path::new("/w/one")),
            vec![PathBuf::from("/w/one")]
        );
        assert_eq!(
            hide_in(&file, Path::new("/w/two")),
            vec![PathBuf::from("/w/one"), PathBuf::from("/w/two")]
        );
        // It is the file that holds them, not this process.
        assert_eq!(
            read_hidden(&file).unwrap(),
            vec![PathBuf::from("/w/one"), PathBuf::from("/w/two")]
        );
        assert_eq!(
            unhide_in(&file, Path::new("/w/one")),
            vec![PathBuf::from("/w/two")]
        );
        // Unhiding what isn't hidden changes nothing.
        assert_eq!(
            unhide_in(&file, Path::new("/w/one")),
            vec![PathBuf::from("/w/two")]
        );
        assert_eq!(read_hidden(&file).unwrap(), vec![PathBuf::from("/w/two")]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn hidden_file_read_error_does_not_clobber() {
        let dir = std::env::temp_dir().join(format!("agentex-hidden-{}", session::new_id()));
        let file = dir.join("hidden-folders");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let before = b"/w/one\n/w/two\n\xff";
        std::fs::write(&file, before).unwrap();
        assert!(read_hidden(&file).is_err());
        assert_eq!(hide_in(&file, Path::new("/w/three")), Vec::<PathBuf>::new());
        assert_eq!(std::fs::read(&file).unwrap(), before);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn hidden_file_preserves_whitespace_and_refuses_line_breaks() {
        let dir = std::env::temp_dir().join(format!("agentex-hidden-{}", session::new_id()));
        let file = dir.join("hidden-folders");
        let _ = std::fs::remove_dir_all(&dir);
        let spaced = PathBuf::from("/w/ one ");
        assert_eq!(hide_in(&file, &spaced), vec![spaced.clone()]);
        assert_eq!(read_hidden(&file).unwrap(), vec![spaced.clone()]);
        // A newline would split one path into two, so it is not hidden.
        assert_eq!(hide_in(&file, Path::new("/w/two\n/three")), vec![spaced]);
        assert_eq!(read_hidden(&file).unwrap(), vec![PathBuf::from("/w/ one ")]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_paths_are_not_hidden() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let dir = std::env::temp_dir().join(format!("agentex-hidden-{}", session::new_id()));
        let file = dir.join("hidden-folders");
        let _ = std::fs::remove_dir_all(&dir);
        let bad = PathBuf::from(OsString::from_vec(b"/w/\xff".to_vec()));
        assert_eq!(hide_in(&file, &bad), Vec::<PathBuf>::new());
        assert_eq!(read_hidden(&file).unwrap(), Vec::<PathBuf>::new());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
