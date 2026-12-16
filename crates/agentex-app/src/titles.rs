//! Keep the sidebar and header on the latest requested title while the
//! session loop is busy. State belongs to session ids, not the active view.
use std::collections::HashMap;

use super::SessionMeta;

#[derive(Default)]
pub(crate) struct Titles {
    revision: u64,
    pending: HashMap<String, (u64, String)>,
}

impl Titles {
    pub fn pending(&self, id: &str) -> bool {
        self.pending.contains_key(id)
    }

    pub fn begin(&mut self, id: &str, title: &str, rows: &mut [SessionMeta]) -> u64 {
        self.revision += 1;
        self.pending
            .insert(id.into(), (self.revision, title.into()));
        if let Some(row) = rows.iter_mut().find(|row| row.id == id) {
            title.clone_into(&mut row.title);
        }
        self.revision
    }

    /// The session loop writes in order, but reply tasks can wake in either
    /// order. Only the latest reply can release the optimistic title.
    pub fn finish(&mut self, id: &str, request: u64) -> bool {
        if self.pending.get(id).is_none_or(|(n, _)| *n != request) {
            return false;
        }
        self.pending.remove(id);
        self.invalidate_scans();
        true
    }

    /// A fresh scan follows every completion, including synchronous saves.
    pub fn invalidate_scans(&mut self) {
        self.revision += 1;
    }

    /// Capture before starting a scan, including scans sent to a worker.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn apply(&self, revision: u64, mut rows: Vec<SessionMeta>, current: &mut Vec<SessionMeta>) {
        if revision != self.revision {
            return;
        }
        for row in &mut rows {
            if let Some((_, title)) = self.pending.get(&row.id) {
                row.title.clone_from(title);
            }
        }
        *current = rows;
    }
}
