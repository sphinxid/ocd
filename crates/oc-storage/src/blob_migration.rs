//! The file side of 2.4.5's blob migrations (`20261130201611_blob_catalog`, `20261202041631_blob_hash`,
//! `20261202051500_blob_hash_cleanup`): before `blob_v2` the store kept each blob as a file named by its ID, with no
//! row. The catalog migration gives each such file a row, the hash migration names every file by the SHA-256 of its
//! bytes (rows with the same bytes end on one file), and the cleanup removes the old names once that has committed.

use std::io::Read;
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection};
use sha2::{Digest, Sha256};

/// `BlobStore.DIRECTORY`, under the data folder.
pub const DIRECTORY: &str = "blobs";

/// `Blob.ID`: `^blob_[0-9a-f]{12}[0-9A-Za-z]{14}$`.
pub fn is_id(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("blob_") else { return false };
    rest.len() == 26
        && rest.as_bytes()[..12].iter().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
        && rest.as_bytes()[12..].iter().all(u8::is_ascii_alphanumeric)
}

/// `adoptLegacyBlobs`: a row per old `blob_*` file, its type read from its first 64 bytes as on a new write, its
/// times the file's mtime. A file that can't be read is left as it is rather than holding up the upgrade.
pub fn adopt_legacy_blobs(c: &Connection, directory: &Path) -> anyhow::Result<()> {
    // Any listing error adopts nothing (2.6.4 also tolerates a runtime whose `readdir` throws instead of rejecting).
    let Ok(entries) = std::fs::read_dir(directory) else { return Ok(()) };
    let mut names: Vec<String> =
        entries.filter_map(|e| e.ok()).filter_map(|e| e.file_name().into_string().ok()).filter(|n| is_id(n)).collect();
    names.sort();
    for id in names {
        match legacy_row(&directory.join(&id)) {
            Ok((mime, size, time)) => {
                c.execute(
                    "INSERT OR IGNORE INTO blob_v2 (id, mime, bytes, time_created, time_updated) VALUES (?, ?, ?, ?, ?)",
                    params![id, mime, size, time, time],
                )?;
            }
            Err(cause) => tracing::warn!(id, %cause, "skipped an old blob file that could not be read"),
        }
    }
    Ok(())
}

fn legacy_row(file: &Path) -> std::io::Result<(String, i64, i64)> {
    let handle = std::fs::File::open(file)?;
    let info = std::fs::metadata(file)?;
    let mut head = Vec::with_capacity(64);
    (&handle).take(64).read_to_end(&mut head)?;
    let mime = oc_util::media_type::detect_media_type(&head).unwrap_or("application/octet-stream").to_string();
    let mtime = info
        .modified()?
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as f64 / 1e6)
        .unwrap_or_else(|e| -(e.duration().as_nanos() as f64 / 1e6));
    Ok((mime, info.len() as i64, mtime.round() as i64))
}

/// A row the hash migration carried over, and the hash its file is linked to.
#[derive(Debug, Clone)]
pub struct Hashed {
    pub id: String,
    pub hash: String,
}

/// The SHA-256 of a file's bytes, as lowercase hex.
pub fn hash_file(file: &Path) -> std::io::Result<String> {
    let mut handle = std::fs::File::open(file)?;
    let mut hash = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = handle.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(hex::encode(hash.finalize()))
}

/// Whether a read error clears up on its own (2.5.1, #69195): a lock (`EBUSY`, `EAGAIN`) or a full file table
/// (`EMFILE`, `ENFILE`), as Node names them. On Windows those are the codes libuv turns into `EBUSY` and `EMFILE`.
pub fn is_transient(error: &std::io::Error) -> bool {
    if matches!(error.kind(), std::io::ErrorKind::ResourceBusy | std::io::ErrorKind::WouldBlock) {
        return true;
    }
    let Some(code) = error.raw_os_error() else { return false };
    #[cfg(unix)]
    {
        [libc::EBUSY, libc::EAGAIN, libc::EMFILE, libc::ENFILE].contains(&code)
    }
    #[cfg(windows)]
    {
        // ERROR_TOO_MANY_OPEN_FILES (EMFILE), ERROR_SHARING_VIOLATION and ERROR_LOCK_VIOLATION (EBUSY).
        [4, 32, 33].contains(&code)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = code;
        false
    }
}

thread_local! {
    static HASH_OVERRIDE: std::cell::RefCell<Option<Box<dyn Fn(&Path) -> std::io::Result<String>>>> =
        const { std::cell::RefCell::new(None) };
}

/// Runs `body` with `hash` standing in for [`hash_file`] in [`hash_rows`] on this thread, for tests that need a read
/// error no file system gives on demand.
#[doc(hidden)]
pub fn with_hash_override<R>(hash: impl Fn(&Path) -> std::io::Result<String> + 'static, body: impl FnOnce() -> R) -> R {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            HASH_OVERRIDE.with(|o| *o.borrow_mut() = None);
        }
    }
    HASH_OVERRIDE.with(|o| *o.borrow_mut() = Some(Box::new(hash)));
    let _reset = Reset;
    body()
}

fn hash_for_migration(file: &Path) -> std::io::Result<String> {
    HASH_OVERRIDE.with(|o| match o.borrow().as_ref() {
        Some(hash) => hash(file),
        None => hash_file(file),
    })
}

/// The middle of `20261202041631_blob_hash`: every `blob_v2` row whose file can be read is copied into
/// `__new_blob_v2` with its file's hash. A lock or a full file table clears up on its own, so those fail the
/// migration, which rolls back and runs again at the next start (2.5.1). Retrying can't fix any other error (a missing
/// or permanently unreadable file), so that row isn't carried over rather than keeping the server from starting.
pub fn hash_rows(c: &Connection, directory: Option<&Path>) -> anyhow::Result<Vec<Hashed>> {
    let ids: Vec<String> = c.prepare("SELECT id FROM blob_v2")?.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
    let mut hashed = Vec::new();
    for id in ids {
        let result = match directory {
            Some(dir) => hash_for_migration(&dir.join(&id)),
            None => Err(std::io::Error::new(std::io::ErrorKind::NotFound, "no data folder")),
        };
        match result {
            Ok(hash) => hashed.push(Hashed { id, hash }),
            Err(error) if is_transient(&error) => {
                return Err(anyhow::Error::new(error).context(format!("could not read blob {id}; the upgrade runs again at the next start")));
            }
            Err(error) => tracing::warn!(id, %error, "dropped a blob whose file could not be read"),
        }
    }
    for row in &hashed {
        c.execute(
            "INSERT INTO __new_blob_v2 (id, session_id, hash, mime, bytes, name, width, height, duration_ms, metadata, time_created, time_updated)
             SELECT id, session_id, ?, mime, bytes, name, width, height, duration_ms, metadata, time_created, time_updated
             FROM blob_v2 WHERE id = ?",
            params![row.hash, row.id],
        )?;
    }
    Ok(hashed)
}

/// The end of `20261202041631_blob_hash`: each old file is linked, not moved, to its hash, so a rerun after a failed
/// commit still finds every old file; the cleanup migration removes them. Rows with the same bytes end on one file.
pub fn link_hashed(directory: &Path, hashed: &[Hashed]) -> anyhow::Result<()> {
    for row in hashed {
        link_once(&directory.join(&row.id), &directory.join(&row.hash))?;
    }
    Ok(())
}

/// `linkOnce`: a file system without hard links gets a copy instead, renamed into place so the hash file only
/// appears whole.
pub fn link_once(from: &Path, to: &Path) -> std::io::Result<()> {
    match std::fs::hard_link(from, to) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(_) => {
            let base = from.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let mut part: PathBuf = to.as_os_str().to_owned().into();
            part.as_mut_os_string().push(format!(".{base}.part"));
            std::fs::copy(from, &part)?;
            std::fs::rename(&part, to)
        }
    }
}

/// `20261202051500_blob_hash_cleanup`: removes the files the hash migration linked to their hash, once that has
/// committed. Safe to rerun.
pub fn remove_old_names(c: &Connection, directory: &Path) -> anyhow::Result<()> {
    let ids: Vec<String> = c.prepare("SELECT id FROM blob_v2")?.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
    for id in ids {
        match std::fs::remove_file(directory.join(&id)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}
