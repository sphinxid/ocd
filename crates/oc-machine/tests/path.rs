//! Environment paths and machine path rules (2.4.5 `environment/path.ts`), against upstream's cases in
//! `machine-path.test.ts` and `environments.test.ts`; and the ranges a read across a link is made of.

use oc_machine::path::{self, Parsed, Rules, Typed};

fn parsed(environment: &str, path: &str) -> Option<Parsed> {
    Some(Parsed { environment: environment.into(), path: path.into() })
}

#[test]
fn parses_environment_paths_as_upstream_does() {
    let cases: &[(&str, Option<(&str, &str)>)] = &[
        ("gpu:/work/train.py", Some(("gpu", "/work/train.py"))),
        ("gpu:/work/../a", Some(("gpu", "/work/../a"))),
        ("gpu-2:/x", Some(("gpu-2", "/x"))),
        ("gpu:/a//b", Some(("gpu", "/a//b"))),
        ("gpu:/", Some(("gpu", "/"))),
        ("gpu:~/notes", Some(("gpu", "~/notes"))),
        ("gpu:~", Some(("gpu", "~"))),
        ("local:/x", Some(("local", "/x"))),
        ("C:/Users/x", None),
        ("C:\\x", None),
        ("skill://thing", None),
        ("https://host/x", None),
        ("gpu:relative", None),
        ("gpu:", None),
        ("/plain/path", None),
        ("relative/a:b/c", None),
        (":only", None),
        ("todo:list.txt", None),
        ("win:C:\\Users\\app", Some(("win", "C:\\Users\\app"))),
        ("win:C:/Users/app", Some(("win", "C:/Users/app"))),
        ("win:~/app", Some(("win", "~/app"))),
        ("win:C:relative", None),
        ("win:\\\\server\\share", Some(("win", "\\\\server\\share"))),
        ("win:\\foo", Some(("win", "\\foo"))),
        ("wrk_box:C:\\x", None),
        ("C:\\Users\\app", None),
        ("local:/tmp/out.txt", Some(("local", "/tmp/out.txt"))),
        ("local:~/notes.md", Some(("local", "~/notes.md"))),
        ("wrk_01JXYZ:/workspace/app.ts", Some(("wrk_01JXYZ", "/workspace/app.ts"))),
        ("wrk_:/x", None),
        ("local:relative", None),
    ];
    for (input, expected) in cases {
        let expected = expected.and_then(|(e, p)| parsed(e, p));
        assert_eq!(path::parse(input), expected, "{input}");
    }
    let windows_host = cfg!(windows);
    assert_eq!(path::parse("local:C:\\x").is_some(), windows_host);
    assert_eq!(path::parse("local:\\\\server\\share\\x").is_some(), windows_host);
}

#[test]
fn escapes_environment_shaped_local_paths() {
    assert_eq!(path::local("local:/tmp", false), "./local:/tmp");
    assert_eq!(path::local("wrk_1:/app", false), "./wrk_1:/app");
    assert_eq!(path::local("gpu:/work", false), "./gpu:/work");
    assert_eq!(path::local("gpu:/work", true), "gpu:/work");
    assert_eq!(path::local("src/index.ts", false), "src/index.ts");
}

#[test]
fn refuses_typos_and_relative_paths_on_known_machines() {
    let unknown = |_: &str| false;
    for typo in ["GPU:/work/x", "GPU:~/notes", "GPU:C:\\Users\\x", "GPU:\\\\server\\share\\x", "LOCAL:/etc/passwd", "My_Box:/etc/passwd", "WRK_01JXYZ:/workspace", "wrk_:/x"] {
        assert!(matches!(path::typed(typo, unknown), Err(Typed::NotFound(_))), "{typo}");
    }
    for allowed in ["HTTPS://host/x", "https://host/x", "skill://thing", "C:/Users/x", "C:\\Users\\x", "./GPU:/work/x", "relative/GPU:/work/x", "TODO:notes.txt", "12:30/log.txt"] {
        assert_eq!(path::typed(allowed, unknown), Ok(None), "{allowed}");
    }
    let known = |_: &str| true;
    assert_eq!(path::typed("C:\\Users\\app", known), Ok(None));
    assert_eq!(path::typed("win:C:\\Users\\app", known), Ok(parsed("win", "C:\\Users\\app")));
    let error = path::typed("win:C:app", known).unwrap_err();
    assert_eq!(error, Typed::NotAbsolute { machine: "win".into(), windows: false });
    assert_eq!(
        error.to_string(),
        "Machine paths are absolute or start with ~/: write win:/… or win:~/… (for a local folder with that name, start with ./)"
    );
    assert_eq!(
        Typed::NotAbsolute { machine: "win".into(), windows: true }.to_string(),
        "Machine paths are absolute or start with ~/: write win:C:\\… or win:~/… (for a local folder with that name, start with ./)"
    );
    assert_eq!(Typed::NotFound("GPU".into()).to_string(), "No machine named \"GPU\".");
}

#[test]
fn follows_node_path_rules_for_posix_and_windows() {
    let posix = Rules { windows: false };
    let win = Rules { windows: true };
    assert_eq!(posix.normalize("/work/../a//b/"), "/a/b/");
    assert_eq!(posix.normalize("/.."), "/");
    assert_eq!(posix.join("/home/me", "/notes"), "/home/me/notes");
    assert_eq!(posix.join("/home/me", ""), "/home/me");
    assert!(posix.is_absolute("/x") && !posix.is_absolute("x"));
    assert_eq!(posix.basename("/a/b.txt"), "b.txt");
    assert_eq!(posix.dirname("/a/b.txt"), "/a");
    assert_eq!(posix.dirname("/a"), "/");

    assert_eq!(win.root("C:\\Users"), "C:\\");
    assert_eq!(win.root("C:/Users"), "C:\\");
    assert_eq!(win.root("C:rel"), "C:");
    assert_eq!(win.root("\\foo"), "\\");
    assert_eq!(win.root("\\\\server\\share\\x"), "\\\\server\\share\\");
    assert_eq!(win.normalize("C:/Users/../app/./x"), "C:\\app\\x");
    assert_eq!(win.join("C:\\Users\\me", "/notes"), "C:\\Users\\me\\notes");
    assert!(win.is_absolute("C:\\x") && win.is_absolute("\\x") && !win.is_absolute("C:x"));
    assert_eq!(win.basename("C:\\a\\b.txt"), "b.txt");
    assert_eq!(win.dirname("C:\\a\\b.txt"), "C:\\a");
    assert_eq!(win.dirname("C:\\a"), "C:\\");
}

#[test]
fn shows_windows_drive_paths_with_forward_slashes_and_shares_as_written() {
    let win = Rules { windows: true };
    assert_eq!(path::resource("gpu", "/work/a", Rules { windows: false }), "gpu:/work/a");
    assert_eq!(path::resource("win", "C:\\Users\\app\\a.txt", win), "win:C:/Users/app/a.txt");
    let share = path::resource("win", "\\\\server\\share\\a.txt", win);
    assert_eq!(share, "win:\\\\server\\share\\a.txt");
    assert_eq!(path::parse(&share), parsed("win", "\\\\server\\share\\a.txt"));
}

#[test]
fn reads_ahead_small_first_then_doubling_to_four_mebibytes() {
    use oc_machine::files::{FIRST_CHUNK_BYTES as F, REMOTE_CHUNK_BYTES as R, ranges};
    assert_eq!(ranges(0, 0, None), vec![]);
    assert_eq!(ranges(10, 5, None), vec![(10, 5)]);
    let all = ranges(0, 20 * 1024 * 1024, None);
    assert_eq!(all[..5], [(0, F), (F, 2 * F), (3 * F, 4 * F), (7 * F, 8 * F), (15 * F, R)]);
    assert!(all.iter().skip(4).all(|(_, l)| *l <= R));
    assert_eq!(all.iter().map(|(_, l)| l).sum::<u64>(), 20 * 1024 * 1024);
    // Under workerd's 8 MiB cap, three reads fit: each at most 2 MiB.
    assert!(ranges(0, 20 * 1024 * 1024, Some(8 * 1024 * 1024)).iter().all(|(_, l)| *l <= 2 * 1024 * 1024));
}

#[tokio::test]
async fn read_ahead_ends_at_the_first_short_read_or_failure() {
    use futures::StreamExt;
    let data: Vec<u8> = (0..700_000u32).map(|i| i as u8).collect();
    let source = std::sync::Arc::new(data.clone());
    let read = move |offset: u64, length: u64| {
        let source = source.clone();
        async move {
            let start = (offset as usize).min(source.len());
            let end = (start + length as usize).min(source.len());
            Ok::<_, String>(source[start..end].to_vec())
        }
    };
    let chunks: Vec<_> = oc_machine::files::read_ahead(0, 10_000_000, None, read).collect().await;
    let joined: Vec<u8> = chunks.into_iter().flat_map(|c| c.unwrap()).collect();
    assert_eq!(joined, data);

    let failing = |offset: u64, length: u64| async move { if offset == 0 { Ok(vec![1; length as usize]) } else { Err("gone".to_string()) } };
    let chunks: Vec<_> = oc_machine::files::read_ahead(0, 10_000_000, None, failing).collect().await;
    assert_eq!(chunks.len(), 2);
    assert!(chunks[0].is_ok() && chunks[1] == Err("gone".into()));
}

// 2.5.1 (#69227, `tool-machine.test.ts`): a copy from a machine reads ahead with at most 3 MiB in flight, so each read
// is at most 1 MiB and three go at once; and each read takes the chunk cap as it is when that read is made, so a
// transfer whose chunk size shrinks part way reads smaller from the next read on.
#[tokio::test]
async fn read_ahead_keeps_three_reads_in_flight_and_reads_the_cap_again_for_each() {
    use futures::StreamExt;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    const K: u64 = 1024;
    let size = 6 * 1024 * K + 7;
    let data: Arc<Vec<u8>> = Arc::new((0..size).map(|i| (i % 253) as u8).collect());
    let made = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let (running, most) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let read = {
        let (data, made, running, most) = (data.clone(), made.clone(), running.clone(), most.clone());
        move |offset: u64, length: u64| {
            made.lock().push((offset, length));
            let (data, running, most) = (data.clone(), running.clone(), most.clone());
            async move {
                let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                most.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                running.fetch_sub(1, Ordering::SeqCst);
                let start = (offset as usize).min(data.len());
                let end = (start + length as usize).min(data.len());
                Ok::<_, String>(data[start..end].to_vec())
            }
        }
    };
    let chunks: Vec<_> = oc_machine::files::read_ahead_capped(0, u64::MAX, Some(3 * 1024 * K), || 4 * 1024 * K, read).collect().await;
    let joined: Vec<u8> = chunks.iter().flat_map(|c| c.clone().unwrap()).collect();
    assert_eq!(joined, *data);
    assert!(chunks.iter().all(|c| c.as_ref().unwrap().len() as u64 <= 1024 * K));
    let made = made.lock().clone();
    assert_eq!(made[..4], [(0, 256 * K), (256 * K, 512 * K), (768 * K, 1024 * K), (1792 * K, 1024 * K)]);
    assert!(made.iter().all(|(_, length)| *length <= 1024 * K));
    assert_eq!(most.load(Ordering::SeqCst), 3);

    // The cap drops to 64 KiB once the first read was made: every later read is at most that.
    let cap = Arc::new(AtomicU64::new(4 * 1024 * K));
    let made = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let read = {
        let (data, made, cap) = (data.clone(), made.clone(), cap.clone());
        move |offset: u64, length: u64| {
            made.lock().push((offset, length));
            cap.store(64 * K, Ordering::SeqCst);
            let data = data.clone();
            async move {
                let start = (offset as usize).min(data.len());
                let end = (start + length as usize).min(data.len());
                Ok::<_, String>(data[start..end].to_vec())
            }
        }
    };
    let chunks: Vec<_> = {
        let cap = cap.clone();
        oc_machine::files::read_ahead_capped(0, u64::MAX, Some(3 * 1024 * K), move || cap.load(Ordering::SeqCst), read).collect().await
    };
    let joined: Vec<u8> = chunks.into_iter().flat_map(|c| c.unwrap()).collect();
    assert_eq!(joined, *data);
    let made = made.lock().clone();
    assert_eq!(made[0], (0, 256 * K));
    assert!(made[1..].iter().all(|(_, length)| *length <= 64 * K), "{made:?}");
}
