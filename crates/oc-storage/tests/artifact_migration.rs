//! 2.4.6's artifact migrations (`database-migration.test.ts` "moves artifact KV records to the artifact table and
//! leaves every other key") and the `artifact` table store.

use oc_storage::artifact::{ArtifactRow, DEFAULT_MANIFEST};
use oc_storage::db::Database;
use oc_storage::migrate;

type Moved = (String, String, Option<String>, String, String, String, String, String, i64, i64);

fn record(id: &str, provider: &str, session: Option<&str>) -> String {
    let mut info = serde_json::json!({
        "id": id,
        "provider": provider,
        "title": format!("{provider} page"),
        "entry": "index.html",
        "url": format!("https://{provider}.example.test/{id}/"),
        "time": { "created": 100, "updated": 200 },
    });
    if let Some(s) = session {
        info["sessionID"] = s.into();
    }
    serde_json::json!({ "info": info, "directory": "/repo", "projectID": "prj_1" }).to_string()
}

#[test]
fn moves_artifact_kv_records_to_the_artifact_table_and_leaves_every_other_key() {
    let db = Database::memory_through("20261123115523_space").unwrap();
    let keys = [
        ("artifact:item:art_console", record("art_console", "console", Some("ses_1"))),
        ("artifact:item:art_local", record("art_local", "local", None)),
        ("artifact:item:art_plugin", record("art_plugin", "cloudflare", None)),
        // `LIKE 'artifact:item:%'` would take these: `_` matches any character, and `;` sorts right after `:`.
        ("artifact:itemXart_lookalike", "{}".into()),
        ("artifact:item;", "{}".into()),
        ("plugin:0063:artifact-slug:art_console", serde_json::json!("console-page-onsole").to_string()),
    ];
    db.with(|c| {
        for (key, value) in &keys {
            c.execute("INSERT INTO kv VALUES (?, ?, 1, 1)", rusqlite::params![key, value])?;
        }
        Ok(())
    })
    .unwrap();

    migrate::apply_through(&db, "20261125001949_artifact").unwrap();
    let moved: Vec<Moved> = db
        .with(|c| {
            let mut s = c.prepare(
                "SELECT id, project_id, session_id, directory, provider, title, entry, url, time_created, time_updated FROM artifact ORDER BY id",
            )?;
            let rows = s
                .query_map([], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?))
                })?
                .collect();
            rows
        })
        .unwrap();
    let expected: Vec<Moved> = [("art_console", "console", Some("ses_1")), ("art_local", "local", None), ("art_plugin", "cloudflare", None)]
        .into_iter()
        .map(|(id, provider, session)| {
            (
                id.to_string(),
                "prj_1".to_string(),
                session.map(str::to_string),
                "/repo".to_string(),
                provider.to_string(),
                format!("{provider} page"),
                "index.html".to_string(),
                format!("https://{provider}.example.test/{id}/"),
                100,
                200,
            )
        })
        .collect();
    assert_eq!(moved, expected);
    let left: Vec<String> = db
        .with(|c| {
            let mut s = c.prepare("SELECT key FROM kv ORDER BY key")?;
            let rows = s.query_map([], |r| r.get(0))?.collect();
            rows
        })
        .unwrap();
    assert_eq!(left, ["artifact:item;", "artifact:itemXart_lookalike", "plugin:0063:artifact-slug:art_console"]);

    // Console's and local artifacts get the audience they had; another plugin's stays unknown.
    migrate::apply_through(&db, "20261125002931_artifact-provider").unwrap();
    type Provider = (String, Option<String>, Option<String>, String, Option<String>);
    let rows: Vec<Provider> = db
        .with(|c| {
            let mut s = c.prepare("SELECT id, visibility, destination, manifest, receipt FROM artifact ORDER BY id")?;
            let rows = s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.collect();
            rows
        })
        .unwrap();
    let manifest = r#"{"spa":false,"bindings":[],"crons":[]}"#.to_string();
    assert_eq!(
        rows,
        [
            ("art_console".to_string(), Some("private".to_string()), None, manifest.clone(), None),
            ("art_local".to_string(), Some("local".to_string()), Some("local".to_string()), manifest.clone(), None),
            ("art_plugin".to_string(), None, None, manifest, None),
        ]
    );

    // The rest apply over it, and the store reads the moved rows.
    migrate::apply(&db, None).unwrap();
    let ids: i64 = db.with(|c| c.query_row("SELECT count(*) FROM migration", [], |r| r.get(0))).unwrap();
    assert_eq!(ids, 74);
    let local = db.artifact_get("art_local", "prj_1").unwrap().unwrap();
    assert_eq!(
        (local.title.as_str(), local.time_created, local.time_updated, local.visibility.as_deref()),
        ("local page", 100.0, 200.0, Some("local"))
    );
    assert_eq!(db.artifact_get("art_local", "prj_2").unwrap(), None);
    assert_eq!(db.artifact_locate("art_plugin").unwrap().as_deref(), Some("/repo"));
}

fn row(id: &str, project: &str, session: Option<&str>, provider: &str, updated: f64) -> ArtifactRow {
    ArtifactRow {
        id: id.into(),
        project_id: project.into(),
        session_id: session.map(str::to_string),
        directory: format!("/{project}"),
        provider: provider.into(),
        title: id.into(),
        entry: "index.html".into(),
        url: format!("/api/experimental/artifacts/{id}/view/"),
        visibility: None,
        destination: None,
        manifest: DEFAULT_MANIFEST.into(),
        receipt: None,
        time_created: 1.0,
        time_updated: updated,
    }
}

/// `Artifact.list`: the project's rows, filtered by session and provider, `time_updated DESC, id DESC`; lookups are
/// by ID within the project, `locate` across projects.
#[test]
fn lists_a_projects_artifacts_newest_first() {
    let db = Database::memory().unwrap();
    for r in [
        row("art_a", "prj_1", Some("ses_1"), "local", 5.0),
        row("art_b", "prj_1", None, "local", 9.0),
        row("art_c", "prj_1", Some("ses_1"), "console", 9.0),
        row("art_d", "prj_2", Some("ses_1"), "local", 20.0),
    ] {
        db.artifact_insert(&r).unwrap();
    }
    let ids = |rows: Vec<ArtifactRow>| rows.into_iter().map(|r| r.id).collect::<Vec<_>>();
    assert_eq!(ids(db.artifact_list("prj_1", None, None).unwrap()), ["art_c", "art_b", "art_a"]);
    assert_eq!(ids(db.artifact_list("prj_1", Some("ses_1"), None).unwrap()), ["art_c", "art_a"]);
    assert_eq!(ids(db.artifact_list("prj_1", None, Some("local")).unwrap()), ["art_b", "art_a"]);
    assert_eq!(ids(db.artifact_list("prj_1", Some("ses_1"), Some("local")).unwrap()), ["art_a"]);
    assert_eq!(ids(db.artifact_list("prj_3", None, None).unwrap()), Vec::<String>::new());

    // Whole millisecond times are stored as integers, like upstream's driver binds them.
    let kind: String = db.with(|c| c.query_row("SELECT typeof(time_updated) FROM artifact WHERE id = 'art_a'", [], |r| r.get(0))).unwrap();
    assert_eq!(kind, "integer");

    let mut a = db.artifact_get("art_a", "prj_1").unwrap().unwrap();
    assert_eq!(a, row("art_a", "prj_1", Some("ses_1"), "local", 5.0));
    assert_eq!(db.artifact_get("art_d", "prj_1").unwrap(), None);
    assert_eq!(db.artifact_locate("art_d").unwrap().as_deref(), Some("/prj_2"));

    // An update writes its title, entry, URL, session, provider columns and time; it moves to the front.
    a.title = "renamed".into();
    a.session_id = None;
    a.visibility = Some("public".into());
    a.destination = Some("cloud:acct_1".into());
    a.manifest = r#"{"assets":"dist","spa":true,"bindings":[],"crons":[]}"#.into();
    a.receipt = Some(r#"{"script":"art_a"}"#.into());
    a.time_updated = 30.0;
    db.artifact_update(&a).unwrap();
    assert_eq!(db.artifact_get("art_a", "prj_1").unwrap().unwrap(), a);
    assert_eq!(ids(db.artifact_list("prj_1", None, None).unwrap()), ["art_a", "art_c", "art_b"]);

    db.artifact_delete("art_a").unwrap();
    assert_eq!(db.artifact_locate("art_a").unwrap(), None);
    assert_eq!(ids(db.artifact_list("prj_1", None, None).unwrap()), ["art_c", "art_b"]);
}
