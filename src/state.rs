//! Saved progress, so a stopped download can continue where it stopped.

use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};

pub const STATE_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SegmentState {
    /// First byte of this part (inclusive).
    pub start: u64,
    /// Last byte of this part (inclusive).
    pub end: u64,
    /// Bytes already on disk for this part.
    pub done: u64,
}

impl SegmentState {
    pub fn len(&self) -> u64 {
        self.end.saturating_sub(self.start) + 1
    }

    pub fn is_valid(&self) -> bool {
        self.end >= self.start && self.done <= self.len()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct State {
    pub version: u32,
    pub url: String,
    pub total: u64,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub segments: Vec<SegmentState>,
}

impl State {
    /// True when this saved progress belongs to the same file on the same server.
    pub fn matches(
        &self,
        url: &str,
        total: u64,
        etag: &Option<String>,
        last_modified: &Option<String>,
    ) -> bool {
        self.version == STATE_VERSION
            && self.url == url
            && self.total == total
            && self.etag == *etag
            && self.last_modified == *last_modified
    }

    pub fn load(path: &Path) -> Option<State> {
        let text = std::fs::read(path).ok()?;
        serde_json::from_slice(&text).ok()
    }

    /// Write the file in one step: a crash never leaves a half written state file.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let tmp = tmp_path(path);
        let data = serde_json::to_vec(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
        {
            let mut file = std::fs::File::create(&tmp)?;
            file.write_all(&data)?;
            file.sync_all()?;
        }
        std::fs::rename(&tmp, path)
    }
}

fn tmp_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".tmp");
    PathBuf::from(name)
}
