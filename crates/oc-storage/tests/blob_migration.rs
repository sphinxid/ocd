//! 2.4.5's blob migrations (`blob-store.test.ts` "the upgrade gives files the old store wrote a row each, then names
//! them by hash"): the catalog adopts the old `blob_*` files as rows, the hash migration names each file by its
//! SHA-256 (rows with the same bytes share one), a rerun after a failed commit still finds the old files, and the
//! cleanup removes the old names.

use oc_storage::blob_migration;
use oc_storage::db::Database;
use oc_storage::migrate::MIGRATIONS;
use sha2::{Digest, Sha256};

// A PNG signature and IHDR: enough for the type.
const PNG: [u8; 24] = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13, 0x49, 0x48, 0x44, 0x52, 0, 0, 0, 3, 0, 0, 0, 2];

fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn statements(id: &str) -> Vec<&'static str> {
    let sql = MIGRATIONS.iter().find(|(i, _)| *i == id).unwrap().1;
    sql.split("\n--> statement-breakpoint\n").map(str::trim).filter(|s| !s.is_empty()).collect()
}

const BLOB_IDS: [&str; 3] = ["20261130201611_blob_catalog", "20261202041631_blob_hash", "20261202051500_blob_hash_cleanup"];

/// A database file as 2.4.3 left it as far as blobs go: no `blob_v2`, the three blob migrations not run.
fn before_blob_v2(path: &std::path::Path) -> rusqlite::Connection {
    let c = rusqlite::Connection::open(path).unwrap();
    c.execute_batch(oc_storage::migrate::SCHEMA).unwrap();
    c.execute_batch("DROP TABLE blob_v2").unwrap();
    c.execute_batch("CREATE TABLE \"migration\" (id TEXT PRIMARY KEY, time_completed INTEGER NOT NULL)").unwrap();
    for id in oc_storage::migrate::ids().into_iter().filter(|id| !BLOB_IDS.contains(id)) {
        c.execute("INSERT INTO migration (id, time_completed) VALUES (?, 0)", [id]).unwrap();
    }
    c
}

fn files(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> =
        std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    names
}

#[test]
fn the_upgrade_gives_files_the_old_store_wrote_a_row_each_then_names_them_by_hash() {
    let dir = tempfile::tempdir().unwrap();
    let blobs = dir.path().join(blob_migration::DIRECTORY);
    std::fs::create_dir_all(&blobs).unwrap();
    let id = oc_schema::id::descending("blob");
    let copy = oc_schema::id::descending("blob");
    let gone = oc_schema::id::descending("blob");
    let text = oc_schema::id::descending("blob");
    for name in [&id, &copy, &gone] {
        std::fs::write(blobs.join(name), PNG).unwrap();
    }
    std::fs::write(blobs.join(&text), b"plain words").unwrap();
    std::fs::write(blobs.join("notes.txt"), "not a blob").unwrap();
    // A directory named like a blob can't be read as one; it is skipped.
    let directory = oc_schema::id::descending("blob");
    std::fs::create_dir(blobs.join(&directory)).unwrap();
    let path = dir.path().join("opencode.db");

    let mut c = before_blob_v2(&path);
    // The catalog migration, as `Database::open` runs it.
    for st in statements(BLOB_IDS[0]) {
        c.execute_batch(st).unwrap();
    }
    blob_migration::adopt_legacy_blobs(&c, &blobs).unwrap();
    c.execute("INSERT INTO migration (id, time_completed) VALUES (?, 0)", [BLOB_IDS[0]]).unwrap();
    let adopted: Vec<(String, String, i64)> = c
        .prepare("SELECT id, mime, bytes FROM blob_v2 ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let mut expected = vec![
        (id.clone(), "image/png".to_string(), 24),
        (copy.clone(), "image/png".to_string(), 24),
        (gone.clone(), "image/png".to_string(), 24),
        (text.clone(), "application/octet-stream".to_string(), 11),
    ];
    expected.sort();
    assert_eq!(adopted, expected);
    std::fs::remove_file(blobs.join(&gone)).unwrap();

    // A commit that fails after the files were linked; the rerun still finds them.
    {
        let tx = c.transaction().unwrap();
        let stmts = statements(BLOB_IDS[1]);
        tx.execute_batch(stmts[0]).unwrap();
        let hashed = blob_migration::hash_rows(&tx, Some(&blobs)).unwrap();
        for st in &stmts[1..] {
            tx.execute_batch(st).unwrap();
        }
        blob_migration::link_hashed(&blobs, &hashed).unwrap();
        tx.rollback().unwrap();
    }
    drop(c);

    let db = Database::open(&path, dir.path()).unwrap();
    let rows: Vec<(String, String, String)> = db
        .with(|c| {
            let mut s = c.prepare("SELECT id, hash, mime FROM blob_v2 ORDER BY id")?;
            let rows = s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            rows.collect()
        })
        .unwrap();
    let mut expected = vec![
        (id.clone(), sha256(&PNG), "image/png".to_string()),
        (copy.clone(), sha256(&PNG), "image/png".to_string()),
        (text.clone(), sha256(b"plain words"), "application/octet-stream".to_string()),
    ];
    expected.sort();
    assert_eq!(rows, expected);
    let mut left = vec![sha256(&PNG), sha256(b"plain words"), directory.clone(), "notes.txt".to_string()];
    left.sort();
    assert_eq!(files(&blobs), left);
    assert_eq!(std::fs::read(blobs.join(sha256(&PNG))).unwrap(), PNG);
    let n: i64 = db.with(|c| c.query_row("SELECT count(*) FROM migration", [], |r| r.get(0))).unwrap();
    assert_eq!(n, 78);
}

/// A database with no old blob folder migrates to an empty catalog.
#[test]
fn no_blob_folder_means_an_empty_catalog() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("opencode.db");
    drop(before_blob_v2(&path));
    let db = Database::open(&path, dir.path()).unwrap();
    let n: i64 = db.with(|c| c.query_row("SELECT count(*) FROM blob_v2", [], |r| r.get(0))).unwrap();
    assert_eq!(n, 0);
    assert!(!dir.path().join(blob_migration::DIRECTORY).exists());
}

/// `linkOnce`: an existing hash file is kept; otherwise the old file is linked (or copied) to its hash.
#[test]
fn link_once_keeps_an_existing_hash_file() {
    let dir = tempfile::tempdir().unwrap();
    let from = dir.path().join("blob_a");
    let to = dir.path().join("hash");
    std::fs::write(&from, b"new").unwrap();
    std::fs::write(&to, b"old").unwrap();
    blob_migration::link_once(&from, &to).unwrap();
    assert_eq!(std::fs::read(&to).unwrap(), b"old");
    std::fs::remove_file(&to).unwrap();
    blob_migration::link_once(&from, &to).unwrap();
    assert_eq!(std::fs::read(&to).unwrap(), b"new");
    assert_eq!(files(dir.path()), ["blob_a", "hash"]);
}

#[test]
fn blob_ids_are_strict() {
    assert!(blob_migration::is_id(&oc_schema::id::descending("blob")));
    assert!(!blob_migration::is_id("blob_0123456789abAAAAAAAAAAAAA"));
    assert!(!blob_migration::is_id("blob_0123456789AbAAAAAAAAAAAAAA"));
    assert!(!blob_migration::is_id("blob_0123456789ab../../../etc/"));
    assert!(!blob_migration::is_id("notes.txt"));
}

/// Old blob files after the catalog migration, as `Database::open` runs it: `before_blob_v2` plus the catalog, so a
/// test can change a file before the hash migration reads it.
fn after_catalog(dir: &std::path::Path, names: &[&str]) -> std::path::PathBuf {
    let blobs = dir.join(blob_migration::DIRECTORY);
    std::fs::create_dir_all(&blobs).unwrap();
    for name in names {
        std::fs::write(blobs.join(name), PNG).unwrap();
    }
    let c = before_blob_v2(&dir.join("opencode.db"));
    for st in statements(BLOB_IDS[0]) {
        c.execute_batch(st).unwrap();
    }
    blob_migration::adopt_legacy_blobs(&c, &blobs).unwrap();
    c.execute("INSERT INTO migration (id, time_completed) VALUES (?, 0)", [BLOB_IDS[0]]).unwrap();
    blobs
}

fn blob_rows(db: &Database) -> Vec<String> {
    db.with(|c| {
        let mut s = c.prepare("SELECT id FROM blob_v2 ORDER BY id")?;
        let rows = s.query_map([], |r| r.get(0))?;
        rows.collect()
    })
    .unwrap()
}

/// 2.5.1 `blob-store.test.ts` "the upgrade drops a blob whose file can't be read rather than holding up startup": a
/// file no retry can read (a symlink to itself fails with `ELOOP`) loses its row, the others are kept.
// Creating a file symlink can require elevated privileges on Windows.
#[cfg(unix)]
#[test]
fn the_upgrade_drops_a_blob_whose_file_cant_be_read_rather_than_holding_up_startup() {
    let dir = tempfile::tempdir().unwrap();
    let kept = oc_schema::id::descending("blob");
    let broken = oc_schema::id::descending("blob");
    let blobs = after_catalog(dir.path(), &[&kept, &broken]);
    std::fs::remove_file(blobs.join(&broken)).unwrap();
    std::os::unix::fs::symlink(blobs.join(&broken), blobs.join(&broken)).unwrap();

    let db = Database::open(&dir.path().join("opencode.db"), dir.path()).unwrap();
    assert_eq!(blob_rows(&db), [kept.clone()]);
    let hash: String = db.with(|c| c.query_row("SELECT hash FROM blob_v2 WHERE id = ?", [&kept], |r| r.get(0))).unwrap();
    assert_eq!(std::fs::read(blobs.join(hash)).unwrap(), PNG);
}

/// 2.5.1 (#69195): a lock or a full file table (`EBUSY`, `EAGAIN`, `EMFILE`, `ENFILE`) fails the hash migration,
/// which rolls back (no row, no migration record, the old files where they were) and runs again at the next start;
/// any other read error still drops the row.
#[test]
fn a_transient_read_error_fails_the_upgrade_which_runs_again_at_the_next_start() {
    let mut transient = vec![std::io::Error::from(std::io::ErrorKind::ResourceBusy)];
    #[cfg(unix)]
    transient.extend([libc::EBUSY, libc::EAGAIN, libc::EMFILE, libc::ENFILE].map(std::io::Error::from_raw_os_error));
    #[cfg(windows)]
    transient.extend([4, 32, 33].map(std::io::Error::from_raw_os_error));
    for error in transient {
        assert!(blob_migration::is_transient(&error), "{error:?}");
        let label = format!("{error:?}");
        let dir = tempfile::tempdir().unwrap();
        let first = oc_schema::id::descending("blob");
        let busy = oc_schema::id::descending("blob");
        let blobs = after_catalog(dir.path(), &[&first, &busy]);
        let path = dir.path().join("opencode.db");

        let failing = busy.clone();
        let error = std::cell::Cell::new(Some(error));
        let opened = blob_migration::with_hash_override(
            move |file| match file.file_name().and_then(|n| n.to_str()) == Some(failing.as_str()) {
                true => Err(error.take().unwrap_or_else(|| std::io::Error::other("asked twice"))),
                false => blob_migration::hash_file(file),
            },
            || Database::open(&path, dir.path()),
        );
        assert!(opened.is_err(), "{label}");
        {
            let c = rusqlite::Connection::open(&path).unwrap();
            let done: Vec<String> =
                c.prepare("SELECT id FROM migration ORDER BY id").unwrap().query_map([], |r| r.get(0)).unwrap().collect::<Result<_, _>>().unwrap();
            assert!(done.contains(&BLOB_IDS[0].to_string()), "{label}");
            assert!(!done.contains(&BLOB_IDS[1].to_string()), "{label}");
            let columns: Vec<String> =
                c.prepare("PRAGMA table_info(blob_v2)").unwrap().query_map([], |r| r.get(1)).unwrap().collect::<Result<_, _>>().unwrap();
            assert!(!columns.contains(&"hash".to_string()), "{label}");
            let exists: Option<i64> =
                c.query_row("SELECT 1 FROM sqlite_master WHERE name = '__new_blob_v2'", [], |r| r.get(0)).ok();
            assert_eq!(exists, None, "{label}");
        }
        let mut names = vec![first.clone(), busy.clone()];
        names.sort();
        assert_eq!(files(&blobs), names, "{label}");

        // The next start reads the file and finishes the upgrade.
        let db = Database::open(&path, dir.path()).unwrap();
        assert_eq!(blob_rows(&db), names, "{label}");
        assert_eq!(files(&blobs), [sha256(&PNG)], "{label}");
    }

    // Any other error still drops the row, without failing the upgrade.
    let dir = tempfile::tempdir().unwrap();
    let kept = oc_schema::id::descending("blob");
    let denied = oc_schema::id::descending("blob");
    after_catalog(dir.path(), &[&kept, &denied]);
    let path = dir.path().join("opencode.db");
    let failing = denied.clone();
    let db = blob_migration::with_hash_override(
        move |file| match file.file_name().and_then(|n| n.to_str()) == Some(failing.as_str()) {
            true => Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
            false => blob_migration::hash_file(file),
        },
        || Database::open(&path, dir.path()),
    )
    .unwrap();
    assert_eq!(blob_rows(&db), [kept]);
    assert!(!blob_migration::is_transient(&std::io::Error::from(std::io::ErrorKind::NotFound)));
}
