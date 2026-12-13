// Shared by the status_* hidden tests of the `status-card` group (see
// run_status.sh): a throwaway git repository and the fields of a row.

#[allow(dead_code)]
mod common {
    use std::path::{Path, PathBuf};
    use std::process::Command;

    pub fn git_env(dir: &Path, args: &[&str], env: &[(&str, String)]) -> String {
        let mut cmd = Command::new("git");
        cmd.arg("-C")
            .arg(dir)
            .args(["-c", "user.name=T", "-c", "user.email=t@example.com"])
            .args(["-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"])
            .args(args);
        for (k, v) in env {
            cmd.env(k, v);
        }
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    pub fn git(dir: &Path, args: &[&str]) -> String {
        git_env(dir, args, &[])
    }

    /// A new, empty folder for one test.
    pub fn folder(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos();
        let dir = std::env::temp_dir().join(format!(
            "agentex-hidden-{name}-{}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    /// A repository on `main` with no commits.
    pub fn empty_repo(name: &str) -> PathBuf {
        let dir = folder(name).join("proj");
        std::fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q", "-b", "main"]);
        dir
    }

    /// A repository on `main` with one commit holding `a.txt`.
    pub fn repo(name: &str) -> PathBuf {
        let dir = empty_repo(name);
        std::fs::write(dir.join("a.txt"), "a\n").unwrap();
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-q", "-m", "first"]);
        dir
    }

    pub fn now_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    }

    pub fn fields(text: &str) -> Vec<String> {
        text.split(" · ").map(|f| f.trim().to_string()).collect()
    }

    pub fn rows_of(
        report: &agentex_core::status::StatusReport,
        kind: agentex_core::status::StatusKind,
    ) -> Vec<agentex_core::status::StatusRow> {
        report
            .rows
            .iter()
            .filter(|r| r.kind == kind)
            .cloned()
            .collect()
    }
}
