//! The Code Mode snapshot store (`codemode/snapshots.ts`, `snapshot-file.ts` and `snapshot-sweep.ts`, 2.4.5): a
//! suspended run is kept at `<cache>/codemode/<runID>.snapshot` until a wait resumes it. ocd saves no interpreter
//! snapshot: a run a planned handoff saves for resume by replay (S16, `codemode_runs`) is a header whose state holds
//! the run's input and journal, under a fingerprint of ocd's own, with no program bytes. A file from upstream (or
//! another build) is discarded with its call, and stale files are cleaned up as 2.4.5 does. The sweep only runs with
//! `full_codemode` on.
//!
//! A file is the magic `OPENCODE_CODEMODE_SNAPSHOT`, a version byte (1), the header's length as a little-endian u32,
//! the header JSON (`{fingerprint, runID, sessionID, state}`) and then the program's bytes.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const MAGIC: &str = "OPENCODE_CODEMODE_SNAPSHOT";
pub const VERSION: u8 = 1;
/// The most a snapshot file may hold, header included.
pub const MAX_BYTES: usize = 64 * 1024 * 1024;
pub const DIRECTORY: &str = "codemode";
pub const RETENTION: Duration = Duration::from_secs(7 * 24 * 3600);
/// A file younger than this may belong to a write in progress, so a sweep leaves it alone even when not kept.
pub const GRACE: Duration = Duration::from_secs(3600);
/// How often the sweep repeats.
pub const SWEEP_EVERY: Duration = Duration::from_secs(3600);

const EXTENSION: &str = ".snapshot";
const TEMPORARY: &str = ".tmp";
const VERSION_OFFSET: usize = MAGIC.len();
const LENGTH_OFFSET: usize = VERSION_OFFSET + 1;
const HEADER_OFFSET: usize = LENGTH_OFFSET + 4;

/// What a suspended run saves beside its program: the build it ran on, its run and session, and its call rows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Header {
    pub fingerprint: String,
    #[serde(rename = "runID")]
    pub run_id: String,
    #[serde(rename = "sessionID")]
    pub session_id: String,
    /// Opaque run state: step rows, the call.key -> row map and diff baselines.
    pub state: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Saved {
    pub header: Header,
    pub bytes: Vec<u8>,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Code mode snapshot is {size} bytes, over the {max} byte limit")]
    TooLarge { size: usize, max: usize },
    #[error("Could not save Code Mode snapshot {}", serde_json::to_string(.run_id).unwrap_or_default())]
    Write { run_id: String, cause: String },
}

/// The file store under a cache directory.
#[derive(Debug, Clone)]
pub struct Store {
    directory: PathBuf,
}

/// A run ID becomes a file name, so it must stay one path segment.
pub fn safe_run_id(run_id: &str) -> bool {
    !run_id.is_empty() && run_id != "." && run_id != ".." && !run_id.contains(['/', '\\', '\0'])
}

impl Store {
    pub fn new(cache: &Path) -> Store {
        Store { directory: cache.join(DIRECTORY) }
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    fn file(&self, run_id: &str) -> PathBuf {
        self.directory.join(format!("{run_id}{EXTENSION}"))
    }

    /// A failed write leaves no snapshot behind.
    pub fn write(&self, run_id: &str, header: &Header, bytes: &[u8]) -> Result<(), Error> {
        let fail = |cause: String| Error::Write { run_id: run_id.to_string(), cause };
        if !safe_run_id(run_id) {
            return Err(fail("Unsafe Code Mode run ID".into()));
        }
        let json = serde_json::to_vec(header).map_err(|e| fail(e.to_string()))?;
        let size = HEADER_OFFSET + json.len() + bytes.len();
        if size > MAX_BYTES {
            return Err(Error::TooLarge { size, max: MAX_BYTES });
        }
        let mut content = Vec::with_capacity(size);
        content.extend_from_slice(MAGIC.as_bytes());
        content.push(VERSION);
        content.extend_from_slice(&(json.len() as u32).to_le_bytes());
        content.extend_from_slice(&json);
        content.extend_from_slice(bytes);
        // The temporary file sits beside its destination so the rename replaces it in one step.
        let temporary = self.directory.join(format!("{run_id}.{}{TEMPORARY}", uuid::Uuid::new_v4()));
        let written = (|| -> std::io::Result<()> {
            std::fs::create_dir_all(&self.directory)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&self.directory, std::fs::Permissions::from_mode(0o700))?;
            }
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&temporary)?;
            std::io::Write::write_all(&mut file, &content)?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&temporary, self.file(run_id))
        })();
        written.map_err(|e| {
            let _ = std::fs::remove_file(&temporary);
            fail(e.to_string())
        })
    }

    /// A missing or unreadable snapshot is none; a damaged one is deleted before returning none.
    pub fn read(&self, run_id: &str) -> Option<Saved> {
        if !safe_run_id(run_id) {
            return None;
        }
        let target = self.file(run_id);
        let info = std::fs::metadata(&target).ok()?;
        if !info.is_file() {
            return None;
        }
        let discard = || {
            let _ = std::fs::remove_file(&target);
            None
        };
        if info.len() > MAX_BYTES as u64 {
            return discard();
        }
        // A read that fails for a temporary reason is not damage, so the file stays for a later attempt.
        let content = std::fs::read(&target).ok()?;
        // The file may have grown between the stat and the read.
        if content.len() > MAX_BYTES {
            return discard();
        }
        match parse(&content) {
            Some(saved) if saved.header.run_id == run_id => Some(saved),
            _ => discard(),
        }
    }

    pub fn remove(&self, run_id: &str) {
        if safe_run_id(run_id) {
            let _ = std::fs::remove_file(self.file(run_id));
        }
    }

    /// Deletes snapshots `keep` rejects (once past the grace period) and snapshots older than `max_age`, and stale
    /// temporary files. `keep` is evaluated once, and only when there is a file the sweep might delete.
    /// A `keep` that fails (`None`) ends the sweep without deleting anything.
    pub fn sweep(&self, keep: impl FnOnce() -> Option<HashSet<String>>, max_age: Option<Duration>) {
        let Ok(entries) = std::fs::read_dir(&self.directory) else { return };
        let targets: Vec<String> = entries
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|name| name.ends_with(EXTENSION) || name.ends_with(TEMPORARY))
            .collect();
        if targets.is_empty() {
            return;
        }
        let Some(keep) = keep() else { return };
        let now = SystemTime::now();
        let cutoff = now.checked_sub(max_age.unwrap_or(RETENTION));
        let grace = now.checked_sub(GRACE);
        for name in targets {
            let target = self.directory.join(&name);
            let limit = if name.ends_with(TEMPORARY) || !keep.contains(&name[..name.len() - EXTENSION.len()]) {
                grace
            } else {
                cutoff
            };
            remove_if_older(&target, limit);
        }
    }
}

/// A file whose modified time is unknown is never deleted, since its age can't be told.
fn remove_if_older(target: &Path, cutoff: Option<SystemTime>) {
    let Some(cutoff) = cutoff else { return };
    let Ok(modified) = std::fs::metadata(target).and_then(|m| m.modified()) else { return };
    if modified < cutoff {
        let _ = std::fs::remove_file(target);
    }
}

fn parse(content: &[u8]) -> Option<Saved> {
    if content.len() < HEADER_OFFSET || !content.starts_with(MAGIC.as_bytes()) || content[VERSION_OFFSET] != VERSION {
        return None;
    }
    let length = u32::from_le_bytes(content[LENGTH_OFFSET..HEADER_OFFSET].try_into().ok()?) as usize;
    let end = HEADER_OFFSET.checked_add(length)?;
    if length == 0 || end > content.len() {
        return None;
    }
    let text = std::str::from_utf8(&content[HEADER_OFFSET..end]).ok()?;
    let header: Header = serde_json::from_str(text).ok()?;
    Some(Saved { header, bytes: content[end..].to_vec() })
}

/// `CodeModeSnapshotSweep.keep`: the run IDs a snapshot still belongs to: an execute call whose part is running in a
/// session holding an execution claim or a running Code Mode job, and a Code Mode job that has not settled.
pub fn keep(c: &rusqlite::Connection) -> rusqlite::Result<HashSet<String>> {
    let mut s = c.prepare(
        "WITH active AS (
           SELECT id FROM session_v2 WHERE time_suspended IS NOT NULL
           UNION
           SELECT session_id FROM job WHERE kind = 'codemode' AND status = 'running'
         )
         SELECT json_extract(part.data, '$.state.data.runID') AS runID
         FROM session_part AS part
         WHERE part.session_id IN (SELECT id FROM active)
           AND part.type = 'tool'
           AND json_extract(part.data, '$.state.status') = 'running'
           AND json_extract(part.data, '$.state.data.runID') IS NOT NULL
         UNION ALL
         SELECT json_extract(content.value, '$.state.data.runID') AS runID
         FROM session_message AS message, json_each(message.data, '$.content') AS content
         WHERE message.session_id IN (SELECT id FROM active)
           AND message.type = 'assistant'
           AND json_array_length(message.data, '$.content') > 0
           AND json_extract(content.value, '$.type') = 'tool'
           AND json_extract(content.value, '$.state.status') = 'running'
           AND json_extract(content.value, '$.state.data.runID') IS NOT NULL
         UNION ALL
         SELECT id AS runID FROM job WHERE kind = 'codemode' AND status = 'running'",
    )?;
    let rows = s.query_map([], |r| r.get::<_, rusqlite::types::Value>(0))?;
    let mut keep = HashSet::new();
    for row in rows {
        if let rusqlite::types::Value::Text(id) = row? {
            keep.insert(id);
        }
    }
    Ok(keep)
}

/// `CodeModeSnapshotSweep.sweep`: deletes snapshots no running call or job refers to, and stale temporary files.
pub fn sweep(db: &oc_storage::Database, cache: &Path) {
    Store::new(cache).sweep(
        || {
            db.with(keep)
                .inspect_err(|error| tracing::warn!(error = %error, "failed to sweep Code Mode snapshots"))
                .ok()
        },
        None,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(run_id: &str) -> Header {
        Header { fingerprint: "test".into(), run_id: run_id.into(), session_id: "ses_1".into(), state: serde_json::json!({"calls": []}) }
    }

    #[test]
    fn round_trips_and_rejects_unsafe_ids() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        store.write("cmr_1", &header("cmr_1"), &[1, 2, 3]).unwrap();
        let saved = store.read("cmr_1").unwrap();
        assert_eq!(saved.header, header("cmr_1"));
        assert_eq!(saved.bytes, vec![1, 2, 3]);
        for id in ["", ".", "..", "a/b", "a\\b", "a\0b"] {
            assert!(!safe_run_id(id));
            assert!(store.write(id, &header(id), &[]).is_err());
            assert!(store.read(id).is_none());
        }
        store.remove("cmr_1");
        assert!(store.read("cmr_1").is_none());
    }
}
