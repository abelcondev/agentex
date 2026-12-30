//! Generated output is identified by Codex, never by scanning the image folder.
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;

pub const TOOL: &str = "codex_generated_image";

fn home() -> Option<PathBuf> {
    std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| dirs::home_dir().map(|p| p.join(".codex")))
}

fn component(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

fn path(thread: &str, id: &str) -> Option<PathBuf> {
    if !component(thread) || !component(id) {
        return None;
    }
    Some(
        home()?
            .join("generated_images")
            .join(thread)
            .join(format!("{id}.png")),
    )
}

pub fn summary(input: &Value) -> String {
    let thread = input["thread"].as_str().unwrap_or_default();
    let id = input["image"].as_str().unwrap_or_default();
    path(thread, id)
        .and_then(|p| p.into_os_string().into_string().ok())
        .unwrap_or_else(|| "Image unavailable".into())
}

/// Recheck at decode time, including after reopening or clicking a thumbnail.
pub fn safe_to_preview(file: &Path) -> bool {
    let Some(home) = home() else { return false };
    let root = home.join("generated_images");
    !file.starts_with(&root) || beneath(&home, file)
}

fn beneath(home: &Path, file: &Path) -> bool {
    let Some(relative) = file.strip_prefix(home).ok() else {
        return false;
    };
    home.canonicalize()
        .ok()
        .zip(file.canonicalize().ok())
        .is_some_and(|(root, actual)| root.join(relative) == actual)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Image {
    pub id: String,
    status: String,
    saved_path: Option<PathBuf>,
}

impl Image {
    pub fn valid(&self, thread: &str) -> bool {
        self.status == "completed"
            && path(thread, &self.id).is_some_and(|expected| {
                self.saved_path
                    .as_ref()
                    .is_none_or(|saved| *saved == expected)
            })
    }
}

/// Some app-server configurations record the extension completion in the
/// rollout without replaying it as a v2 item. Only inspect bytes appended
/// during this turn in the exact session returned by thread/start or resume.
pub(super) struct Rollout(PathBuf, u64);

impl Rollout {
    pub fn start(file: Option<&Path>, thread: &str) -> Option<Self> {
        let file = file?;
        let home = home()?;
        if !component(thread)
            || !file.starts_with(home.join("sessions"))
            || !file
                .file_name()?
                .to_str()?
                .ends_with(&format!("-{thread}.jsonl"))
            || file
                .components()
                .any(|c| c == std::path::Component::ParentDir)
        {
            return None;
        }
        Some(Self(
            file.to_owned(),
            file.metadata().map(|m| m.len()).unwrap_or_default(),
        ))
    }

    pub fn images(self, thread: &str, turn: &str) -> Option<Vec<Image>> {
        if !beneath(&home()?, &self.0) || !self.0.is_file() {
            return None;
        }
        let mut file = std::fs::File::open(self.0).ok()?;
        file.seek(SeekFrom::Start(self.1)).ok()?;
        Some(
            BufReader::new(file)
                .lines()
                .map_while(Result::ok)
                .filter(|line| line.contains("image_gen.generation"))
                .filter_map(|line| completion(&line, thread, turn))
                .collect(),
        )
    }
}

fn completion(line: &str, thread: &str, turn: &str) -> Option<Image> {
    #[derive(Deserialize)]
    struct Record<'a> {
        #[serde(rename = "type")]
        ty: &'a str,
        #[serde(borrow)]
        payload: Payload<'a>,
    }
    #[derive(Deserialize)]
    struct Payload<'a> {
        #[serde(rename = "type")]
        ty: &'a str,
        thread_id: &'a str,
        turn_id: &'a str,
        #[serde(borrow)]
        item: Extension<'a>,
    }
    #[derive(Deserialize)]
    struct Extension<'a> {
        #[serde(rename = "type")]
        ty: &'a str,
        kind: &'a str,
        #[serde(flatten)]
        image: Image,
    }
    let record: Record = serde_json::from_str(line).ok()?;
    let p = record.payload;
    (record.ty == "event_msg"
        && p.ty == "item_completed"
        && p.thread_id == thread
        && p.turn_id == turn
        && p.item.ty == "Extension"
        && p.item.kind == "image_gen.generation")
        .then_some(p.item.image)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_matching_extension_completion_is_a_result() {
        let line = r#"{"type":"event_msg","payload":{"type":"item_completed","thread_id":"th","turn_id":"t","item":{"type":"Extension","kind":"image_gen.generation","id":"exec-1","status":"completed","result":"ignored","savedPath":null}}}"#;
        let image = completion(line, "th", "t").unwrap();
        assert!(image.valid("th"));
        assert_eq!(image.id, "exec-1");
        assert!(completion(line, "other", "t").is_none());
        assert!(completion(line, "th", "later").is_none());
        assert!(completion(&line.replace("item_completed", "item_started"), "th", "t").is_none());
        assert!(completion(&line.replace("Extension", "CommandExecution"), "th", "t").is_none());
        assert!(path("../other", "id").is_none());
        assert!(path("th", "../id").is_none());
    }
}
