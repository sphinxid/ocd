//! The blob store's files as session media use them (2.6.4, #67909): bytes live in `<data>/blobs/<sha256>`, read-only
//! and shared by every blob with them. Session media stage their bytes here and link to them through `blob_v2` rows
//! (see [`crate::stored`]); deleting the last row hands the hash to [`BlobFiles::release`], and [`BlobFiles::reclaim`]
//! removes the file once a fresh transaction finds no row naming it.
//!
//! Upstream reads the blob store from the Effect context of each call; the stored-media functions here run inside a
//! [`crate::Database`] call, which puts its blob folder in scope for the thread ([`current`]). A database without one
//! (in memory, or a runtime without a local disk) keeps media inline (`BlobStore.supported`).

use std::cell::RefCell;
use std::collections::{HashSet, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;

/// `BlobStore.DIRECTORY`, under the data folder.
pub const DIRECTORY: &str = crate::blob_migration::DIRECTORY;

/// One data folder's blob files.
#[derive(Debug)]
pub struct BlobFiles {
    dir: PathBuf,
    /// `released`: hashes whose rows were deleted in a transaction that may still roll back.
    released: Mutex<HashSet<String>>,
}

impl BlobFiles {
    /// The blob folder under `data`.
    pub fn new(data: &Path) -> Self {
        Self { dir: data.join(DIRECTORY), released: Mutex::new(HashSet::new()) }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// `path`: where the bytes with this hash live. Read-only, so copy it before editing.
    pub fn path(&self, hash: &str) -> PathBuf {
        self.dir.join(hash)
    }

    /// `stage`: makes sure the bytes are on disk under their hash, without adding a blob. A file stored before files
    /// were made read-only becomes so here, before a session hands its path out.
    pub fn stage(&self, hash: &str, data: &[u8]) -> std::io::Result<()> {
        let target = self.path(hash);
        if target.exists() {
            set_mode(&target, 0o400);
            return Ok(());
        }
        std::fs::create_dir_all(&self.dir)?;
        let part = self.dir.join(format!("{}.part", oc_schema::id::descending("blob")));
        let written = (|| {
            let mut open = std::fs::OpenOptions::new();
            open.write(true).create(true).truncate(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut open, 0o600);
            let mut file = open.open(&part)?;
            file.write_all(data)?;
            file.sync_all()?;
            drop(file);
            self.publish(&part, hash)
        })();
        if written.is_err() {
            unlink(&part);
        }
        written
    }

    /// `publish`: moves a written `.part` file to its hash, read-only. A file already there has the same bytes, so the
    /// new one is dropped rather than renamed over it; that includes losing a race to another write of the same bytes.
    pub fn publish(&self, part: &Path, hash: &str) -> std::io::Result<()> {
        let target = self.path(hash);
        if target.exists() {
            unlink(part);
            return Ok(());
        }
        set_mode(part, 0o400);
        match std::fs::rename(part, &target) {
            Ok(()) => Ok(()),
            Err(_) if target.exists() => {
                unlink(part);
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// `release`: hashes whose rows were deleted inside a transaction that may still roll back. Each file goes on the
    /// next [`BlobFiles::reclaim`], once a fresh transaction finds no row with its hash.
    pub fn release(&self, hashes: impl IntoIterator<Item = String>) {
        self.released.lock().extend(hashes);
    }

    /// Whether a released hash is waiting for [`BlobFiles::reclaim`].
    pub fn pending(&self, hash: &str) -> bool {
        self.released.lock().contains(hash)
    }

    /// `reclaim`: removes the file of each released hash that no `blob_v2` row names, each in its own write
    /// transaction so a write committing a row with those bytes can't race it. Only released hashes are touched,
    /// never the whole folder, since other databases in the same data folder may use files this one doesn't know.
    pub fn reclaim(&self, db: &crate::Database) {
        let hashes: Vec<String> = self.released.lock().drain().collect();
        for hash in hashes {
            let done = db.immediate(|c| {
                let named = c
                    .query_row("SELECT id FROM blob_v2 WHERE hash = ? LIMIT 1", [&hash], |_| Ok(()))
                    .map(|_| true)
                    .or_else(|e| if e == rusqlite::Error::QueryReturnedNoRows { Ok(false) } else { Err(e) })?;
                if !named {
                    unlink(&self.path(&hash));
                }
                Ok(())
            });
            // Tried again on the next pass, such as when the database was busy.
            if done.is_err() {
                self.released.lock().insert(hash);
            }
        }
    }
}

/// `unlink`: stored files are read-only, and some systems won't delete a read-only file, so it's made writable first.
pub fn unlink(path: &Path) {
    set_mode(path, 0o600);
    let _ = std::fs::remove_file(path);
}

fn set_mode(path: &Path, mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
    }
    #[cfg(not(unix))]
    {
        if let Ok(meta) = std::fs::metadata(path) {
            let mut permissions = meta.permissions();
            permissions.set_readonly(mode & 0o200 == 0);
            let _ = std::fs::set_permissions(path, permissions);
        }
    }
}

thread_local! {
    static CURRENT: RefCell<Option<Arc<BlobFiles>>> = const { RefCell::new(None) };
}

/// The blob files of the database call running on this thread, when its database has a blob folder.
pub fn current() -> Option<Arc<BlobFiles>> {
    CURRENT.with(|c| c.borrow().clone())
}

/// Runs `f` with `files` in scope for [`current`].
pub(crate) fn scope<T>(files: Option<Arc<BlobFiles>>, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<Arc<BlobFiles>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let previous = self.0.take();
            CURRENT.with(|c| *c.borrow_mut() = previous);
        }
    }
    let previous = CURRENT.with(|c| std::mem::replace(&mut *c.borrow_mut(), files));
    let _restore = Restore(previous);
    f()
}

/// Base64 bytes by hash, most recently used last (`cache`). History is re-read on every model step, so the same
/// images would otherwise be read from disk and encoded again each time. Bytes under a hash never change, so entries
/// never go stale.
struct Cache {
    order: VecDeque<String>,
    data: std::collections::HashMap<String, Arc<str>>,
    size: usize,
}

/// `CACHE_LIMIT`: 64 MiB of base64.
pub const CACHE_LIMIT: usize = 64 * 1024 * 1024;

static CACHE: std::sync::LazyLock<Mutex<Cache>> =
    std::sync::LazyLock::new(|| Mutex::new(Cache { order: VecDeque::new(), data: Default::default(), size: 0 }));

/// A cached hash's base64 bytes, marked most recently used.
pub(crate) fn cached(hash: &str) -> Option<Arc<str>> {
    let mut cache = CACHE.lock();
    let hit = cache.data.get(hash).cloned()?;
    if let Some(at) = cache.order.iter().position(|h| h == hash) {
        let h = cache.order.remove(at).unwrap_or_default();
        cache.order.push_back(h);
    }
    Some(hit)
}

/// `remember`: caches a hash's base64 bytes, dropping the least recently used past the limit.
pub(crate) fn remember(hash: &str, data: Arc<str>) {
    let mut cache = CACHE.lock();
    if cache.data.contains_key(hash) {
        return;
    }
    cache.size += data.len();
    cache.data.insert(hash.to_string(), data);
    cache.order.push_back(hash.to_string());
    while cache.size > CACHE_LIMIT {
        let Some(oldest) = cache.order.pop_front() else { break };
        if let Some(value) = cache.data.remove(&oldest) {
            cache.size -= value.len();
        }
    }
}
