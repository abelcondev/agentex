//! Startup concerns of a bundled app: Finder starts it in `/` with launchd's
//! bare environment, so the folder and the shell environment are restored here.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use agentex_core::session;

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

fn last_folder_file() -> PathBuf {
    session::data_dir().join("last-folder")
}

/// The folder open when the app last ran, if it still exists.
pub fn last_folder() -> Option<PathBuf> {
    let text = std::fs::read_to_string(last_folder_file()).ok()?;
    let dir = PathBuf::from(text.trim());
    dir.is_dir().then_some(dir)
}

pub fn remember_folder(dir: &Path) {
    let file = last_folder_file();
    let saved = file
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|_| std::fs::write(&file, dir.to_string_lossy().as_bytes()));
    if let Err(e) = saved {
        eprintln!("could not save the last folder: {e}");
    }
}

/// The folder to open: the command-line argument, else the working directory
/// unless it is `/` (as when launched from Finder), else the last folder, else
/// `home`.
pub fn initial_folder(
    arg: Option<PathBuf>,
    cwd: Option<PathBuf>,
    home: Option<PathBuf>,
) -> PathBuf {
    arg.or_else(|| cwd.filter(|d| d != Path::new("/")))
        .or_else(last_folder)
        .or(home)
        .unwrap_or_else(|| PathBuf::from("."))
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

    #[test]
    fn folder_precedence() {
        let p = |s: &str| Some(PathBuf::from(s));
        assert_eq!(
            initial_folder(p("/arg"), p("/cwd"), p("/home")),
            PathBuf::from("/arg")
        );
        assert_eq!(
            initial_folder(None, p("/cwd"), p("/home")),
            PathBuf::from("/cwd")
        );
    }
}
