//! Model-facing bash output: keep long results useful without filling the
//! context, and leave a bounded copy on disk for an explicit `read`.

use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const TRIM_LINES: usize = 80;
pub const TRIM_BYTES: usize = 24 << 10;
const CONTEXT_LINES: usize = 2;
const TAIL_LINES: usize = 30;
const MAX_KEPT_LINES: usize = 120;
const MAX_TRIMMED_BYTES: usize = 24 << 10;
const MAX_LINE_BYTES: usize = MAX_TRIMMED_BYTES;
const MAX_FILE_BYTES: u64 = 32 << 20;
const MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const TRUNCATION_MARKER: &str = "\n[bash output file reached 32 MiB; remaining output omitted]\n";

pub fn output_dir() -> PathBuf {
    crate::session::data_dir().join("tmp").join("tool-output")
}

/// A unique, private file under the session data directory's output area.
pub fn output_file(dir: &Path) -> std::io::Result<PathBuf> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    loop {
        let path = dir.join(format!("bash-{}.txt", crate::session::new_id()));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(_) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}

/// A best-effort, capped transcript. Once it fails, bash continues without it.
pub struct OutputFile {
    file: Option<File>,
    pub path: PathBuf,
    written: u64,
}

impl OutputFile {
    pub fn create(path: PathBuf) -> Self {
        let file = File::create(&path).ok();
        Self {
            file,
            path,
            written: 0,
        }
    }

    pub fn available(&self) -> bool {
        self.file.is_some()
    }

    pub fn write(&mut self, bytes: &[u8]) {
        let Some(file) = &mut self.file else { return };
        let room = MAX_FILE_BYTES.saturating_sub(self.written) as usize;
        let keep = room.min(bytes.len());
        if file.write_all(&bytes[..keep]).is_err() || file.flush().is_err() {
            let _ = file;
            self.file = None;
            return;
        }
        self.written += keep as u64;
        if keep < bytes.len() && self.written == MAX_FILE_BYTES {
            if file.write_all(TRUNCATION_MARKER.as_bytes()).is_ok() && file.flush().is_ok() {
                self.written += TRUNCATION_MARKER.len() as u64;
            } else {
                self.file = None;
            }
        }
    }

    pub fn finish(&mut self, ending: &str) {
        if !ending.is_empty() {
            self.write(format!("\n{ending}").as_bytes());
        }
        if let Some(file) = &mut self.file {
            let _ = file.flush();
        }
    }
}

/// Save text that is about to be trimmed, for the model's `read` tool.
pub fn save(text: &str, dir: &Path) -> std::io::Result<PathBuf> {
    let path = output_file(dir)?;
    let mut out = OutputFile::create(path.clone());
    out.write(text.as_bytes());
    out.finish("");
    Ok(path)
}

pub fn needs_trim(text: &str) -> bool {
    text.len() > TRIM_BYTES || text.lines().take(TRIM_LINES + 1).count() > TRIM_LINES
}

/// Streaming capture of the real totals, the last lines, and sampled failures.
/// Memory stays bounded even when the command produces hundreds of MiB.
#[derive(Default)]
pub struct Capture {
    total_lines: usize,
    total_bytes: usize,
    tail: VecDeque<String>,
    failures: Vec<usize>,
    failure_count: usize,
    selected: BTreeMap<usize, String>,
    recent: VecDeque<(usize, String)>,
    context_until: usize,
    pending: String,
}

impl Capture {
    pub fn push(&mut self, text: &str) {
        self.total_bytes += text.len();
        self.pending.push_str(text);
        while let Some(nl) = self.pending.find('\n') {
            let mut line = self.pending[..nl].to_string();
            self.pending.drain(..=nl);
            if line.ends_with('\r') {
                line.pop();
            }
            self.line(line);
        }
        // Bound a single enormous line while retaining its useful end.
        if self.pending.len() > MAX_LINE_BYTES * 4 {
            let cut = self.pending.len() - MAX_LINE_BYTES * 2;
            let mut cut = cut;
            while !self.pending.is_char_boundary(cut) {
                cut += 1;
            }
            self.pending.drain(..cut);
        }
    }

    fn line(&mut self, line: String) {
        let index = self.total_lines;
        self.total_lines += 1;
        if looks_like_failure(&line) {
            let room = MAX_KEPT_LINES.saturating_sub(TAIL_LINES);
            if self.failures.len() < room {
                self.failures.push(index);
            } else if room > 0 {
                let slot = (self.failure_count * 7919) % room;
                self.failures[slot] = index;
            }
            self.failure_count += 1;
            for (i, text) in self.recent.iter().rev().take(CONTEXT_LINES).rev() {
                self.selected.insert(*i, text.clone());
            }
            self.context_until = index + CONTEXT_LINES;
        }
        if index <= self.context_until && self.failure_count > 0 {
            self.selected.insert(index, line.clone());
        }
        self.recent.push_back((index, line.clone()));
        if self.recent.len() > CONTEXT_LINES + 1 {
            self.recent.pop_front();
        }
        self.tail.push_back(line);
        if self.tail.len() > TAIL_LINES {
            self.tail.pop_front();
        }
    }

    pub fn finish(mut self) -> Capture {
        if !self.pending.is_empty() {
            let pending = std::mem::take(&mut self.pending);
            self.line(pending);
        }
        self
    }

    pub fn needs_trim(&self) -> bool {
        self.total_bytes > TRIM_BYTES || self.total_lines > TRIM_LINES
    }

    pub fn text(&self) -> String {
        let mut lines = self.selected.clone();
        for (offset, line) in self.tail.iter().enumerate() {
            lines.insert(self.total_lines - self.tail.len() + offset, line.clone());
        }
        let mut out = format!(
            "[bash output trimmed: kept {} of {} lines; full output file unavailable.]",
            lines.len(),
            self.total_lines
        );
        let mut previous = None;
        for (i, line) in lines {
            if previous != Some(i.saturating_sub(1)) {
                out.push_str("\n… [output omitted]");
            }
            out.push('\n');
            out.push_str(&line);
            previous = Some(i);
        }
        out.trim_start().to_string()
    }

    pub fn render(&self, path: &Path) -> String {
        let mut lines = self.selected.clone();
        for (offset, line) in self.tail.iter().enumerate() {
            lines.insert(self.total_lines - self.tail.len() + offset, line.clone());
        }
        render(lines, self.total_lines, self.total_bytes, path)
    }
}

fn render(lines: BTreeMap<usize, String>, total: usize, bytes: usize, path: &Path) -> String {
    let mut lines: BTreeMap<_, _> = lines.into_iter().collect();
    loop {
        let gaps = lines
            .keys()
            .zip(lines.keys().skip(1))
            .filter(|(a, b)| **b != **a + 1)
            .count();
        if lines.len() + gaps <= MAX_KEPT_LINES {
            break;
        }
        let tail_start = total.saturating_sub(TAIL_LINES);
        let remove = lines.keys().find(|i| **i < tail_start).copied();
        let Some(remove) = remove else { break };
        lines.remove(&remove);
    }
    let kept = lines.len();
    let omitted = total - kept;
    let kept_bytes: usize = lines.values().map(String::len).sum();
    let omitted_bytes = bytes.saturating_sub(kept_bytes);
    let mut out = format!(
        "[bash output trimmed: kept {kept} of {total} lines; omitted {omitted} lines ({omitted_bytes} bytes). Full output: {}. Use read with offset/limit to inspect it.]",
        path.display()
    );
    let mut previous = None;
    let mut markers = 0usize;
    let mut remaining = MAX_TRIMMED_BYTES;
    let mut selected_left = kept;
    for (i, line) in lines {
        if let Some(previous_line) = previous
            && previous_line + 1 != i
        {
            out.push_str("\n… [output omitted]");
            markers += 1;
        }
        out.push('\n');
        let line_budget = (remaining / selected_left).max(24);
        let mut end = line.len().min(line_budget.saturating_sub(3));
        while !line.is_char_boundary(end) {
            end -= 1;
        }
        out.push_str(&line[..end]);
        remaining = remaining.saturating_sub(end + 4);
        selected_left -= 1;
        if end < line.len() {
            out.push('…');
        }
        previous = Some(i);
    }
    out.push_str(&format!("\n[bash output has {markers} omitted regions]"));
    out
}

pub fn trim(text: &str, full_output: &Path) -> String {
    let mut capture = Capture::default();
    capture.push(text);
    let capture = capture.finish();
    capture.render(full_output)
}

fn looks_like_failure(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    [
        "error",
        "failed",
        "failure",
        "fatal",
        "panic",
        "exception",
        "traceback",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Short foreground results need no artifact; long ones point at the transcript.
pub fn finish_foreground(text: String, capture: Option<Capture>, full_output: &Path) -> String {
    if let Some(capture) = capture {
        if capture.needs_trim() {
            return capture.render(full_output);
        }
        let _ = fs::remove_file(full_output);
        return text;
    }
    if !needs_trim(&text) {
        let _ = fs::remove_file(full_output);
        return text;
    }
    trim(&text, full_output)
}

/// `bash_output` reads a new chunk. Counts in the header describe that chunk,
/// while the file offset identifies where to continue reading the transcript.
pub fn finish_background(
    text: String,
    full_output: Option<&Path>,
    dir: &Path,
    line_offset: usize,
) -> String {
    if !needs_trim(&text) {
        return text;
    }
    let path = match full_output {
        Some(path) if path.is_file() => path.to_path_buf(),
        _ => match save(&text, dir) {
            Ok(path) => path,
            Err(_) => return text,
        },
    };
    let mut capture = Capture::default();
    capture.push(&text);
    let mut out = capture.finish().render(&path);
    out.push_str(&format!(
        "\n[counts above are for this returned chunk, including its shell status; read the full file at line offset {}.]",
        line_offset
    ));
    out
}

/// Best-effort startup cleanup, intended to run off the UI thread.
pub fn prune_old() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        std::thread::spawn(prune_old_now);
    });
}

fn prune_old_now() {
    let Ok(entries) = fs::read_dir(output_dir()) else {
        return;
    };
    let cutoff = SystemTime::now().checked_sub(MAX_AGE).unwrap_or(UNIX_EPOCH);
    for entry in entries.flatten() {
        let stale = entry
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|modified| modified < cutoff);
        if stale {
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                let _ = fs::remove_dir_all(entry.path());
            } else {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

pub fn remove_session(id: &str) {
    let _ = fs::remove_dir_all(output_dir().join(id));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path() -> PathBuf {
        PathBuf::from("/tmp/agentex-test-output.txt")
    }

    #[test]
    fn under_limit_is_untouched() {
        let text = format!(
            "{}\n",
            (0..TRIM_LINES)
                .map(|_| "short line")
                .collect::<Vec<_>>()
                .join("\n")
        );
        assert!(!needs_trim(&text));
        assert_eq!(
            finish_background(text.clone(), None, Path::new("/unused"), 0),
            text
        );
    }

    #[test]
    fn keeps_errors_with_context_and_the_tail() {
        let mut lines = (0..300).map(|i| format!("line {i}")).collect::<Vec<_>>();
        lines[99] = "ERROR: something failed".into();
        let out = trim(&format!("{}\n", lines.join("\n")), &path());
        assert!(
            out.contains("line 97\nline 98\nERROR: something failed\nline 100\nline 101"),
            "{out}"
        );
        assert!(out.contains("line 298\nline 299"));
        assert!(out.lines().count() <= 150, "{} lines", out.lines().count());
    }

    #[test]
    fn failure_windows_stay_within_the_line_cap() {
        let lines = (0..1000)
            .map(|i| {
                if i % 3 == 0 {
                    format!("ERROR {i}")
                } else {
                    format!("line {i}")
                }
            })
            .collect::<Vec<_>>();
        let out = trim(&format!("{}\n", lines.join("\n")), &path());
        assert!(out.lines().count() <= 150, "{} lines", out.lines().count());
        assert!(out.contains("ERROR 999"), "{out}");
    }

    #[test]
    fn byte_limit_catches_one_long_line_and_preserves_utf8() {
        let text = format!("{}\n{}", "é".repeat(TRIM_BYTES / 2 + 1), "tail");
        assert!(needs_trim(&text));
        let out = trim(&text, &path());
        assert!(out.contains("Full output:"));
        assert!(out.ends_with("omitted regions]"));
        assert!(out.contains("tail"));
        assert!(out.is_char_boundary(out.len()));
    }

    #[test]
    fn long_selected_lines_stay_below_the_global_tool_cap() {
        let text = (0..200)
            .map(|i| format!("{i}: {}", "é".repeat(400)))
            .collect::<Vec<_>>()
            .join("\n");
        let out = trim(&text, &path());
        assert!(out.len() < 24 * 1024 + 512, "{} bytes", out.len());
        assert!(
            out.lines()
                .nth(out.lines().count() - 2)
                .unwrap()
                .starts_with("199:"),
            "{out}"
        );
    }

    #[test]
    fn omitted_regions_have_one_marker() {
        let mut lines = (0..200).map(|i| format!("line {i}")).collect::<Vec<_>>();
        lines[10] = "ERROR: early".into();
        lines[99] = "ERROR: middle".into();
        let out = trim(&lines.join("\n"), &path());
        assert_eq!(out.matches("… [output omitted]").count(), 2, "{out}");
        assert!(out.contains("2 omitted regions"));
        assert!(out.lines().count() <= 150);
    }

    #[test]
    fn save_round_trips_utf8() {
        let dir = std::env::temp_dir().join(format!("agentex-output-test-{}", std::process::id()));
        let text = "one\n日本語\nthree\n";
        let path = save(text, &dir).unwrap();
        assert_eq!(fs::read_to_string(path).unwrap(), text);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn every_failure_keyword_is_recognized() {
        for line in [
            "error: bad",
            "FAILED tests",
            "failure",
            "fatal: no",
            "thread panicked",
            "exception",
            "Traceback (most recent call last):",
        ] {
            assert!(looks_like_failure(line), "{line}");
        }
        assert!(!looks_like_failure("everything succeeded"));
    }
}
