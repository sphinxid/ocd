//! Directory-based cross-process lock (`util/src/flock.ts`), interoperable with the TS implementation.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

#[derive(Debug, Clone)]
pub struct Options {
    pub stale: Duration,
    pub timeout: Duration,
    pub base_delay: Duration,
    pub max_delay: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            stale: Duration::from_secs(60),
            timeout: Duration::from_secs(300),
            base_delay: Duration::from_millis(100),
            max_delay: Duration::from_millis(2000),
        }
    }
}

pub struct Lease {
    dir: PathBuf,
    token: String,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    released: bool,
}

fn mtime_age(p: &Path) -> Option<Duration> {
    let m = std::fs::metadata(p).ok()?.modified().ok()?;
    Some(SystemTime::now().duration_since(m).unwrap_or_default())
}

fn stale(dir: &Path, stale: Duration) -> bool {
    for p in [dir.join("heartbeat"), dir.join("meta.json"), dir.to_path_buf()] {
        if let Some(age) = mtime_age(&p) {
            return age > stale;
        }
    }
    false
}

fn mkdir700(p: &Path) -> std::io::Result<()> {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut b = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(p)
}

/// Windows answers EPERM for a path whose deletion hasn't finished, where other systems say it exists or is gone
/// (2.4.6, #68770).
fn deleting(e: &std::io::Error) -> bool {
    cfg!(windows) && e.kind() == std::io::ErrorKind::PermissionDenied
}

/// `makeLockDir`: waits out the previous owner's deletion, up to 2.5 seconds. A lock root that can't be written also
/// answers EPERM on Windows, so this can't wait for as long as a held lock does.
fn make_lock_dir(dir: &Path) -> std::io::Result<()> {
    let mut attempt = 0;
    loop {
        match mkdir700(dir) {
            Err(e) if deleting(&e) && attempt < 8 => {
                std::thread::sleep(Duration::from_millis(10 << attempt));
                attempt += 1;
            }
            other => return other,
        }
    }
}

fn try_acquire(dir: &Path, opts: &Options) -> anyhow::Result<Option<String>> {
    use std::io::ErrorKind;
    match make_lock_dir(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            if !stale(dir, opts.stale) {
                return Ok(None);
            }
            let breaker = PathBuf::from(format!("{}.breaker", dir.display()));
            match mkdir700(&breaker) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                    if mtime_age(&breaker).is_some_and(|a| a > opts.stale) {
                        let _ = std::fs::remove_dir_all(&breaker);
                    }
                    return Ok(None);
                }
                Err(e) if e.kind() == ErrorKind::NotFound || deleting(&e) => return Ok(None),
                Err(e) => return Err(e.into()),
            }
            let result = (|| -> anyhow::Result<bool> {
                if !stale(dir, opts.stale) {
                    return Ok(false);
                }
                let _ = std::fs::remove_dir_all(dir);
                match make_lock_dir(dir) {
                    Ok(()) => Ok(true),
                    Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(false),
                    Err(e) => Err(e.into()),
                }
            })();
            let _ = std::fs::remove_dir_all(&breaker);
            if !result? {
                return Ok(None);
            }
        }
        Err(e) => return Err(e.into()),
    }
    let token = uuid::Uuid::new_v4().to_string();
    let create_new = |p: PathBuf, body: &str, what: &str| -> anyhow::Result<()> {
        use std::io::Write;
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&p) {
            Ok(mut f) => Ok(f.write_all(body.as_bytes())?),
            Err(_) => {
                let _ = std::fs::remove_dir_all(dir);
                anyhow::bail!("Lock acquired but {what} already existed (possible compromise).")
            }
        }
    };
    create_new(dir.join("heartbeat"), "", "heartbeat")?;
    let meta = serde_json::json!({
        "token": token,
        "pid": std::process::id(),
        "hostname": hostname(),
        "createdAt": crate::log::iso_now(),
    });
    create_new(dir.join("meta.json"), &serde_json::to_string_pretty(&meta)?, "meta.json")?;
    Ok(Some(token))
}

fn hostname() -> String {
    std::fs::read_to_string("/etc/hostname")
        .map(|s| s.trim().to_string())
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_default()
}

fn jitter(d: Duration) -> Duration {
    let ms = d.as_millis() as i64;
    let j = ms * 3 / 10;
    let delta = rand::random_range(-j..=j);
    Duration::from_millis((ms + delta).max(0) as u64)
}

/// Acquire the lock for `key` under `root` (default `<state>/locks`).
pub async fn acquire(root: &Path, key: &str, opts: Options) -> anyhow::Result<Lease> {
    tokio::fs::create_dir_all(root).await?;
    let dir = root.join(format!("{}.lock", crate::hash::fast(key)));
    let deadline = Instant::now() + opts.timeout;
    let mut delay = opts.base_delay;
    let token = loop {
        if let Some(token) = try_acquire(&dir, &opts)? {
            break token;
        }
        if Instant::now() > deadline {
            anyhow::bail!("Timed out waiting for lock: {key}");
        }
        tokio::time::sleep(jitter(delay)).await;
        delay = opts.max_delay.min(Duration::from_millis((delay.as_millis() as f64 * 1.7) as u64));
    };
    let (tx, mut rx) = tokio::sync::oneshot::channel::<()>();
    let heartbeat = dir.join("heartbeat");
    let interval = Duration::from_millis((opts.stale.as_millis() as u64 / 3).max(100));
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(interval);
        tick.tick().await;
        loop {
            tokio::select! {
                _ = &mut rx => break,
                _ = tick.tick() => {
                    if let Ok(f) = std::fs::File::options().write(true).open(&heartbeat) {
                        let _ = f.set_modified(SystemTime::now());
                    }
                }
            }
        }
    });
    Ok(Lease { dir, token, stop: Some(tx), released: false })
}

/// [`acquire`] for a short critical section on a thread that can't await: waits by sleeping and keeps no heartbeat,
/// so the work done under it must finish well inside `opts.stale`.
pub fn acquire_blocking(root: &Path, key: &str, opts: Options) -> anyhow::Result<Lease> {
    std::fs::create_dir_all(root)?;
    let dir = root.join(format!("{}.lock", crate::hash::fast(key)));
    let deadline = Instant::now() + opts.timeout;
    let mut delay = opts.base_delay;
    let token = loop {
        if let Some(token) = try_acquire(&dir, &opts)? {
            break token;
        }
        if Instant::now() > deadline {
            anyhow::bail!("Timed out waiting for lock: {key}");
        }
        std::thread::sleep(jitter(delay));
        delay = opts.max_delay.min(Duration::from_millis((delay.as_millis() as f64 * 1.7) as u64));
    };
    Ok(Lease { dir, token, stop: None, released: false })
}

impl Lease {
    pub fn release(mut self) -> anyhow::Result<()> {
        self.release_inner()
    }

    fn release_inner(&mut self) -> anyhow::Result<()> {
        if std::mem::replace(&mut self.released, true) {
            return Ok(());
        }
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        let raw = std::fs::read_to_string(self.dir.join("meta.json"))
            .map_err(|_| anyhow::anyhow!("Refusing to release: lock is compromised (metadata missing)."))?;
        let parsed: serde_json::Value = serde_json::from_str(&raw)
            .map_err(|_| anyhow::anyhow!("Refusing to release: lock is compromised (metadata invalid)."))?;
        if parsed.get("token").and_then(|t| t.as_str()) != Some(self.token.as_str()) {
            anyhow::bail!("Refusing to release: lock token mismatch (not the owner).");
        }
        std::fs::remove_dir_all(&self.dir)?;
        Ok(())
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let _ = self.release_inner();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The blocking lease shares the lock directory of the async one: a held lock makes the other wait, and
    /// releasing it lets the other in.
    #[test]
    fn a_blocking_lease_excludes_others_until_released() {
        let dir = tempfile::tempdir().unwrap();
        let short = Options { timeout: Duration::from_millis(250), base_delay: Duration::from_millis(20), ..Options::default() };
        let held = acquire_blocking(dir.path(), "/state/prompt-stash.jsonl", Options::default()).unwrap();
        assert!(dir.path().join(format!("{}.lock", crate::hash::fast("/state/prompt-stash.jsonl"))).is_dir());
        assert!(acquire_blocking(dir.path(), "/state/prompt-stash.jsonl", short.clone()).is_err());
        held.release().unwrap();
        let again = acquire_blocking(dir.path(), "/state/prompt-stash.jsonl", short).unwrap();
        drop(again);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    /// 2.4.6 (#68770): only Windows answers EPERM for a lock directory it is still deleting.
    #[test]
    fn only_windows_takes_eperm_for_a_directory_being_deleted() {
        assert_eq!(deleting(&std::io::Error::from(std::io::ErrorKind::PermissionDenied)), cfg!(windows));
        assert!(!deleting(&std::io::Error::from(std::io::ErrorKind::NotFound)));
        assert!(!deleting(&std::io::Error::from(std::io::ErrorKind::AlreadyExists)));
    }

    /// A directory that can be made is made at once, and an existing one is reported as such.
    #[test]
    fn makes_the_lock_directory() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("lock");
        make_lock_dir(&dir).unwrap();
        assert!(dir.is_dir());
        assert_eq!(make_lock_dir(&dir).unwrap_err().kind(), std::io::ErrorKind::AlreadyExists);
    }
}
